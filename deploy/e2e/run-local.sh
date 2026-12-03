#!/usr/bin/env bash
# Full local run-through of a JW Swarm deployment on one machine:
#   private CA + server/node certs -> HAProxy (TLS + mTLS) -> Fleet Manager
#   -> Linux node (real llama.cpp inference on a tiny generated model)
# then deploy/smoke-test.sh against https://localhost:8443.
#
# Needs: haproxy, openssl, python3 with `gguf` and `numpy`, and built
# binaries (cargo build in jw-swarm-fleet-manager and jw-swarm-nodes/linux).
#
#   deploy/e2e/run-local.sh [work_dir]
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
W="${1:-$(mktemp -d)}"
FM_BIN="${FM_BIN:-$REPO/jw-swarm-fleet-manager/target/debug/jw-swarm-fleet-manager}"
NODE_BIN="${NODE_BIN:-$REPO/jw-swarm-nodes/linux/target/debug/jw-swarm-node}"
mkdir -p "$W"
cd "$W"
echo "work dir: $W"

PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
# Local traffic must not go through an HTTP proxy.
export no_proxy='*' NO_PROXY='*'

# --- model + model server -------------------------------------------------
python3 -I "$REPO/deploy/e2e/make-tiny-gguf.py" "$W/tiny.gguf"
SHA=$(sha256sum tiny.gguf | cut -d' ' -f1)
SIZE=$(stat -c %s tiny.gguf)
python3 -m http.server 9000 --bind 127.0.0.1 >http.log 2>&1 & PIDS+=($!)

# --- certificates ------------------------------------------------------------
rm -rf ca node server.pem
"$REPO/deploy/certs/make-ca.sh" "$W/ca" >/dev/null
"$REPO/deploy/certs/make-server-cert.sh" localhost "$W/ca" "$W/server.pem" >/dev/null
"$REPO/deploy/certs/make-node-cert.sh" e2e-node "$W/ca" "$W/node" >/dev/null

# --- HAProxy -------------------------------------------------------------------
sed -e "s#/etc/jw-swarm/server.pem#$W/server.pem#" \
    -e "s#/etc/jw-swarm/ca/ca.crt#$W/ca/ca.crt#" \
    -e "s#bind :443#bind 127.0.0.1:8443#" \
    -e "s#log /dev/log local0#log stderr format raw local0#" \
    "$REPO/deploy/haproxy/haproxy.cfg" >haproxy.cfg
haproxy -c -q -f haproxy.cfg
haproxy -f haproxy.cfg >haproxy.log 2>&1 & PIDS+=($!)

# --- Fleet Manager -------------------------------------------------------------
cat >models.toml <<TOML
[[model]]
alias = "tiny"
display_name = "Tiny e2e model"

[[model.variant]]
vendor = "nvidia"
backend = "llama.cpp"
download_url = "http://127.0.0.1:9000/tiny.gguf"
sha256 = "$SHA"
size_bytes = $SIZE
context_length = 2048
params_billions = 0.001
TOML
rm -f fleet.db*
JW_BIND=127.0.0.1:8080 JW_CATALOG="$W/models.toml" JW_DB="$W/fleet.db" \
JW_API_KEYS=e2e-key JW_ADMIN_TOKEN=e2e-admin JW_NODE_IDENTITY_HEADER=X-Node-CN \
  "$FM_BIN" >fm.log 2>&1 & PIDS+=($!)

# --- Linux node ----------------------------------------------------------------
mkdir -p cfg/jw-swarm-node data
cat >cfg/jw-swarm-node/config.toml <<TOML
fleet_url = "wss://localhost:8443/node/connect"
node_id = "e2e-node"
hostname = "e2e"
node_cert = "$W/node/e2e-node.pem"
ca_cert = "$W/ca/ca.crt"
selected_models = ["tiny"]

[limits]
gpu_power_pct = 100
memory_limit_mb = 2000
TOML
JW_CONFIG_DIR="$W/cfg" JW_DATA_DIR="$W/data" "$NODE_BIN" >node.log 2>&1 & PIDS+=($!)

# --- wait for the model to be served -------------------------------------------
for _ in $(seq 1 60); do
  if curl -sf --cacert ca/ca.crt -H 'Authorization: Bearer e2e-key' \
       https://localhost:8443/v1/models | grep -q '"tiny"'; then
    break
  fi
  sleep 1
done

status=0
BASE_URL=https://localhost:8443 API_KEY=e2e-key ADMIN_TOKEN=e2e-admin \
NODE_PEM="$W/node/e2e-node.pem" CA_CERT="$W/ca/ca.crt" MODEL=tiny \
  "$REPO/deploy/smoke-test.sh" || status=$?

if [ "$status" -ne 0 ]; then
  for f in fm.log node.log haproxy.log; do echo "==== $f"; tail -40 "$f"; done
fi
exit "$status"
