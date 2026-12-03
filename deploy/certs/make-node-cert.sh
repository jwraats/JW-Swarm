#!/usr/bin/env bash
# Issue a client certificate for one node, signed by the private CA.
# Prefer self-service enrollment (`jw-swarm-node enroll`), which keeps the
# private key on the node; use this script for manual provisioning.
#
#   ./make-node-cert.sh <node_id> [ca_dir] [out_dir]
#
# node_id may contain letters, digits, '-', '_' and '.' (max 64) and must
# match the node's config. Produces <out_dir>/<node_id>.pem (cert + key) to
# copy to the node as node.pem, together with ca.crt.
set -euo pipefail

NODE="${1:?usage: $0 <node_id> [ca_dir] [out_dir]}"
CA_DIR="${2:-/etc/jw-swarm/ca}"
OUT="${3:-.}"
DAYS="${NODE_CERT_DAYS:-365}"

if ! [[ "$NODE" =~ ^[A-Za-z0-9._-]{1,64}$ ]]; then
  echo "invalid node_id: $NODE" >&2
  exit 1
fi
mkdir -p "$OUT"
umask 077
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$TMP/node.key"
openssl req -new -key "$TMP/node.key" -subj "/CN=$NODE" -out "$TMP/node.csr"
cat > "$TMP/ext" <<EXT
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=clientAuth
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid,issuer
EXT
openssl x509 -req -in "$TMP/node.csr" -CA "$CA_DIR/ca.crt" -CAkey "$CA_DIR/ca.key" \
  -CAcreateserial -CAserial "$CA_DIR/ca.srl" -days "$DAYS" -sha256 \
  -extfile "$TMP/ext" -out "$TMP/node.crt"

cat "$TMP/node.crt" "$TMP/node.key" > "$OUT/$NODE.pem"
chmod 600 "$OUT/$NODE.pem"
echo "Node certificate: $OUT/$NODE.pem (valid $DAYS days)"
echo "Copy it to the node as node.pem, together with $CA_DIR/ca.crt."
