#!/usr/bin/env bash
# Create the private CA that signs node client certificates (mTLS).
#
#   ./make-ca.sh [out_dir]        default out_dir: /etc/jw-swarm/ca
#
# Produces ca.key (keep secret, 0600) and ca.crt (distribute to nodes and
# HAProxy). Refuses to overwrite an existing CA.
set -euo pipefail

OUT="${1:-/etc/jw-swarm/ca}"
DAYS="${CA_DAYS:-3650}"
CN="${CA_CN:-JW Swarm Node CA}"

if [ -e "$OUT/ca.key" ] || [ -e "$OUT/ca.crt" ]; then
  echo "refusing to overwrite existing CA in $OUT" >&2
  exit 1
fi
mkdir -p "$OUT"
umask 077

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$OUT/ca.key"
openssl req -x509 -new -key "$OUT/ca.key" -sha256 -days "$DAYS" \
  -subj "/CN=$CN" \
  -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -addext "subjectKeyIdentifier=hash" \
  -out "$OUT/ca.crt"
chmod 600 "$OUT/ca.key"
chmod 644 "$OUT/ca.crt"

echo "CA created:"
echo "  $OUT/ca.crt  (public: HAProxy ca-file, copy to every node)"
echo "  $OUT/ca.key  (secret: signs node certs; keep offline or root-only)"
