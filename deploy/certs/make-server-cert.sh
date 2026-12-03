#!/usr/bin/env bash
# Create a TLS server certificate for HAProxy, signed by the private CA.
# For a public deployment use Let's Encrypt instead (see deploy/README.md);
# this is for private networks and local end-to-end testing. Clients then
# need ca.crt in their trust store.
#
#   ./make-server-cert.sh <hostname> [ca_dir] [out_file]
set -euo pipefail

HOST="${1:?usage: $0 <hostname> [ca_dir] [out_file]}"
CA_DIR="${2:-/etc/jw-swarm/ca}"
OUT="${3:-/etc/jw-swarm/server.pem}"
DAYS="${SERVER_CERT_DAYS:-397}"

umask 077
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

if [[ "$HOST" =~ ^[0-9.]+$ ]]; then SAN="IP:$HOST"; else SAN="DNS:$HOST"; fi

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$TMP/server.key"
openssl req -new -key "$TMP/server.key" -subj "/CN=$HOST" -out "$TMP/server.csr"
cat > "$TMP/ext" <<EXT
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=$SAN
EXT
openssl x509 -req -in "$TMP/server.csr" -CA "$CA_DIR/ca.crt" -CAkey "$CA_DIR/ca.key" \
  -CAcreateserial -CAserial "$CA_DIR/ca.srl" -days "$DAYS" -sha256 \
  -extfile "$TMP/ext" -out "$TMP/server.crt"

mkdir -p "$(dirname "$OUT")"
cat "$TMP/server.crt" "$TMP/server.key" > "$OUT"
chmod 600 "$OUT"
echo "Server certificate for $HOST: $OUT"
