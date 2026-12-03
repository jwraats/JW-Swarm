# Fleet Manager — Server Setup

This guide explains how to host the JW Swarm **Fleet Manager** on a server and put **HAProxy** in front of it for TLS termination, routing, and mTLS authentication of inference nodes.

For the overall architecture see the top-level [README](../README.md) and [DESIGN](../DESIGN.md). For the end-to-end flow (including the enrollment handshake) see [sequence.puml](../sequence.puml). For node setup see [jw-swarm-nodes](../jw-swarm-nodes/README.md).

---

## 1. Overview

```
                          :443 (public)
Clients (Opencode) ───┐
                      ├──▶ HAProxy ──▶ Fleet Manager (127.0.0.1:8080)
Inference Nodes ──────┘    (TLS +      - /v1/*        OpenAI API
                            mTLS)      - /node/connect WebSocket tunnel
```

- The **Fleet Manager** listens on a plain HTTP/WebSocket port, bound to localhost.
- **HAProxy** is the only public-facing process. It terminates TLS, enforces **mTLS** for node tunnels, and routes:
  - `/v1/*` → OpenAI-compatible client API
  - `/node/connect` → node WebSocket tunnel
  - `/healthz` → health check

> Security: never expose the Fleet Manager port directly to the internet. Bind it to `127.0.0.1` and let HAProxy be the trust boundary.

## 2. Prerequisites

- A Linux server (Ubuntu/Debian assumed below) with a public DNS name, e.g. `swarm.example.com`.
- Open inbound port **443** (and 80 only if you use ACME HTTP-01 for certs).
- **Rust** toolchain to build, or copy a prebuilt binary. Install via <https://rustup.rs>.
- **HAProxy** ≥ 2.4 (`haproxy -v`).
- A TLS certificate for the public hostname (Let's Encrypt or your own CA).
- A private **CA** for issuing node client certificates (mTLS) — see [§7](#7-mtls-certificates).

## 3. Install

### Option A — Debian package (recommended)

Download the `.deb` from GitHub Releases (built by CI), then:

```sh
sudo apt install ./jw-swarm-fleet-manager_<version>_amd64.deb
```

This installs the binary to `/usr/bin/jw-swarm-fleet-manager`, the catalog to `/etc/jw-swarm/models.toml`, and a systemd unit `jw-swarm-fleet-manager.service` (disabled by default). Skip to [§5](#5-configuration-environment-variables) — the packaged unit already sets sensible defaults; override them with `sudo systemctl edit jw-swarm-fleet-manager`.

### Option B — Build from source

On the server (or build elsewhere and copy the binary):

```sh
git clone <your-repo-url> jw-swarm
cd jw-swarm/jw-swarm-fleet-manager
cargo build --release
# binary at target/release/jw-swarm-fleet-manager
```

## 4. Install files (source build only)

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin jwswarm

sudo mkdir -p /opt/jw-swarm/bin /etc/jw-swarm /var/lib/jw-swarm
sudo cp target/release/jw-swarm-fleet-manager /opt/jw-swarm/bin/
sudo cp config/models.toml /etc/jw-swarm/models.toml

sudo chown -R jwswarm:jwswarm /var/lib/jw-swarm
```

## 5. Configuration (environment variables)

The Fleet Manager is configured entirely via environment variables:

| Variable      | Default              | Purpose                                                        |
| ------------- | -------------------- | -------------------------------------------------------------- |
| `JW_BIND`     | `0.0.0.0:8080`       | Address:port to listen on. **Set to `127.0.0.1:8080`** behind HAProxy. |
| `JW_CATALOG`  | `config/models.toml` | Path to the model catalog (allowlist).                         |
| `JW_DB`       | `fleet.db`           | SQLite path for the persistence/earnings store (P2.5).         |
| `RUST_LOG`    | `info`               | Log level (`error`/`warn`/`info`/`debug`/`trace`).             |
| `JW_API_KEYS` | _(unset)_            | Comma-separated client API keys for `/v1` (`Authorization: Bearer <key>`). Unset means `/v1` is open. |
| `JW_API_KEYS_FILE` | _(unset)_       | File with one client API key per line (`#` comments allowed).   |
| `JW_ADMIN_TOKEN` | _(unset)_         | Bearer token for `/admin/*` and enrollment token management. Unset disables the admin API. Falls back to `JW_ENROLL_ADMIN_TOKEN`. |
| `JW_NODE_IDENTITY_HEADER` | _(unset)_ | Header with the verified client-cert CN from HAProxy (`X-Node-CN`). When set, a node may only register under that name. |

The optional **bootstrap enrollment** API is configured with its own `JW_ENROLL_*` variables — see [§7](#7-mtls-certificates).

With the Debian package, put these in `/etc/jw-swarm/fleet-manager.env` (template: [deploy/fleet-manager.env.example](../deploy/fleet-manager.env.example)); the unit reads it.

## 6. Run as a systemd service

Create `/etc/systemd/system/jw-swarm-fleet-manager.service`:

```ini
[Unit]
Description=JW Swarm Fleet Manager
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=jwswarm
Group=jwswarm
WorkingDirectory=/var/lib/jw-swarm
Environment=JW_BIND=127.0.0.1:8080
Environment=JW_CATALOG=/etc/jw-swarm/models.toml
Environment=JW_DB=/var/lib/jw-swarm/fleet.db
Environment=RUST_LOG=info
ExecStart=/opt/jw-swarm/bin/jw-swarm-fleet-manager
Restart=on-failure
RestartSec=3

# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/jw-swarm

[Install]
WantedBy=multi-user.target
```

Enable and start:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now jw-swarm-fleet-manager
sudo systemctl status jw-swarm-fleet-manager
journalctl -u jw-swarm-fleet-manager -f          # follow logs

# verify it is up locally
curl -s http://127.0.0.1:8080/healthz       # -> ok
```

## 7. mTLS certificates

HAProxy verifies that every inference node presents a client certificate signed by your private CA. Generate a CA and per-node client certs (example using OpenSSL):

```sh
mkdir -p /etc/jw-swarm/ca && cd /etc/jw-swarm/ca

# 1) Private CA (once)
openssl genrsa -out ca.key 4096
openssl req -x509 -new -nodes -key ca.key -sha256 -days 3650 \
  -subj "/CN=JW Swarm Node CA" -out ca.crt

# 2) A client cert for one node (repeat per node, unique CN)
NODE=node-macbook-01
openssl genrsa -out $NODE.key 2048
openssl req -new -key $NODE.key -subj "/CN=$NODE" -out $NODE.csr
openssl x509 -req -in $NODE.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -days 825 -sha256 -out $NODE.crt

# Bundle the node key+cert for distribution to that node
cat $NODE.crt $NODE.key > $NODE.pem
```

Distribute `ca.crt` + the node's `*.pem` (key+cert) to each node over a secure channel. Keep `ca.key` offline/secret.

### Optional: secure bootstrap enrollment API (easier node onboarding)

Fleet Manager includes a minimal enrollment API that keeps private keys on the node:

- `GET /bootstrap/ca.crt` — download node trust CA cert.
- `POST /bootstrap/tokens` — admin creates a one-time token bound to `node_id`.
- `POST /bootstrap/enroll` — node submits `node_id` + `token` + CSR and receives signed client cert.

Enable it with environment variables on Fleet Manager:

```sh
export JW_ENROLL_ENABLE=true
export JW_ENROLL_CA_CERT=/etc/jw-swarm/ca/ca.crt
export JW_ENROLL_CA_KEY=/etc/jw-swarm/ca/ca.key
export JW_ADMIN_TOKEN='replace-with-strong-random-token'

# Optional tuning
export JW_ENROLL_TOKEN_TTL_SECONDS=600
export JW_ENROLL_CERT_DAYS=30
```

Create one enrollment token for a node:

```sh
curl -sS -X POST https://swarm.example.com/bootstrap/tokens \
  -H "authorization: Bearer $JW_ADMIN_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"node_id":"node-macbook-01","ttl_seconds":600}'
```

The token is one-time and expires automatically.

Admin token management endpoints:

- `POST /admin/enrollment/tokens` (same payload as `/bootstrap/tokens`) creates one token and returns `token` + `token_hash`.
- `GET /admin/enrollment/tokens` lists existing tokens and their `used_at` / `expires_at`.
- `DELETE /admin/enrollment/tokens/{token_hash}` revokes a token immediately.

All admin endpoints require `Authorization: Bearer <JW_ADMIN_TOKEN>`. The CSR subject must be exactly `CN=<node_id>` of the token.

The **server** TLS certificate (for `swarm.example.com`) is separate from this CA. With Let's Encrypt, build the PEM HAProxy expects:

```sh
cat /etc/letsencrypt/live/swarm.example.com/fullchain.pem \
    /etc/letsencrypt/live/swarm.example.com/privkey.pem \
    | sudo tee /etc/jw-swarm/server.pem >/dev/null
```

## 8. HAProxy configuration

Use [deploy/haproxy/haproxy.cfg](../deploy/haproxy/haproxy.cfg). It terminates TLS, requires a valid client certificate on `/node/connect`, passes the certificate CN to the Fleet Manager as `X-Node-CN` (after deleting any client-supplied copy), answers 404 for routes that don't exist, and rate-limits `/bootstrap` and `/v1` per IP.

```sh
sudo cp deploy/haproxy/haproxy.cfg /etc/haproxy/haproxy.cfg
sudo haproxy -c -f /etc/haproxy/haproxy.cfg     # check config
sudo systemctl reload haproxy
```

Set `JW_NODE_IDENTITY_HEADER=X-Node-CN` on the Fleet Manager so it enforces that identity.

## 9. Verify end-to-end

```sh
BASE_URL=https://swarm.example.com API_KEY=<client key> ADMIN_TOKEN=<admin token> \
NODE_PEM=/etc/jw-swarm/ca/node-macbook-01.pem deploy/smoke-test.sh
```

See [deploy/README.md](../deploy/README.md) for the full deployment walkthrough, Opencode configuration, and `deploy/e2e/run-local.sh`, which runs the whole chain on one machine.

Point your inference nodes at `wss://swarm.example.com/node/connect` with their client cert, and Opencode at `https://swarm.example.com/v1` as an OpenAI-compatible base URL with one of the API keys.

Catalog note:

- Models only become ready if the catalog entry uses a real artifact URL and a real `sha256`.
- The current macOS node expects llama.cpp-compatible single-file artifacts on Apple Silicon, not Hugging Face MLX repos.

## 10. Operations

- **Logs**: `journalctl -u jw-swarm-fleet-manager -f` and HAProxy logs in `/var/log/haproxy.log`.
- **Update the catalog**: edit `/etc/jw-swarm/models.toml`, then `sudo systemctl restart jw-swarm-fleet-manager`.
- **Upgrade**: build a new binary, `sudo systemctl stop jw-swarm-fleet-manager`, replace `/opt/jw-swarm/bin/jw-swarm-fleet-manager`, `start` again. (With the Debian package: `sudo apt install ./jw-swarm-fleet-manager_<version>_amd64.deb`.)
- **Backup**: persist `/var/lib/jw-swarm/fleet.db` (node identities + earnings ledger).
- **Rotate node certs**: issue a new client cert from the CA and redistribute; revoke by maintaining a CRL referenced in HAProxy (`crl-file`).
