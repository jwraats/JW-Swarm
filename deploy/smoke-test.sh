#!/usr/bin/env bash
# Check a running deployment end to end through HAProxy.
#
#   BASE_URL=https://swarm.example.com API_KEY=... ADMIN_TOKEN=... \
#   NODE_PEM=/path/node.pem CA_CERT=/etc/jw-swarm/ca/ca.crt ./smoke-test.sh
#
# CA_CERT is only needed for curl to trust the server when its certificate
# comes from the private CA. Set MODEL to also run a chat completion against
# a model that a node is serving.
set -uo pipefail

: "${BASE_URL:?set BASE_URL, e.g. https://swarm.example.com}"
API_KEY="${API_KEY:-}"
ADMIN_TOKEN="${ADMIN_TOKEN:-}"
NODE_PEM="${NODE_PEM:-}"
MODEL="${MODEL:-}"
CURL=(curl -sS --max-time 120)
[ -n "${CA_CERT:-}" ] && CURL+=(--cacert "$CA_CERT")

fails=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1 (expected $2, got $3)"; fails=$((fails+1)); fi
}
code() { "${CURL[@]}" -o /dev/null -w '%{http_code}' "$@"; }
ws_code() { # extra curl args...; returns the status of a WebSocket upgrade
  "${CURL[@]}" -o /dev/null -w '%{http_code}' --max-time 3 --http1.1 \
    -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
    -H 'Sec-WebSocket-Key: SGVsbG9KV1N3YXJtMTIzNA==' "$@" "$BASE_URL/node/connect" 2>/dev/null
}

check "healthz"                       200 "$(code "$BASE_URL/healthz")"
check "unknown path is 404"           404 "$(code "$BASE_URL/nope")"
if [ -n "$API_KEY" ]; then
  check "/v1/models without key"      401 "$(code "$BASE_URL/v1/models")"
  check "/v1/models with key"         200 "$(code -H "Authorization: Bearer $API_KEY" "$BASE_URL/v1/models")"
else
  echo "skip API key checks (API_KEY not set)"
fi
check "/admin/nodes without token"    401 "$(code "$BASE_URL/admin/nodes")"
if [ -n "$ADMIN_TOKEN" ]; then
  check "/admin/nodes with token"     200 "$(code -H "Authorization: Bearer $ADMIN_TOKEN" "$BASE_URL/admin/nodes")"
fi
check "node tunnel without cert"      403 "$(ws_code)"
check "spoofed X-Node-CN is ignored"  403 "$(ws_code -H 'X-Node-CN: someone-else')"
if [ -n "$NODE_PEM" ]; then
  check "node tunnel with cert"       101 "$(ws_code --cert "$NODE_PEM")"
fi

if [ -n "$MODEL" ]; then
  out=$("${CURL[@]}" -H "Authorization: Bearer $API_KEY" -H 'content-type: application/json' \
    -d "{\"model\":\"$MODEL\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"Say hello.\"}]}" \
    "$BASE_URL/v1/chat/completions")
  if echo "$out" | grep -q '"completion_tokens"'; then
    echo "ok   chat completion on $MODEL: $(echo "$out" | sed -n 's/.*"content":"\([^"]*\)".*/\1/p' | head -c 80)"
  else
    echo "FAIL chat completion on $MODEL: $out"; fails=$((fails+1))
  fi
fi

[ "$fails" -eq 0 ] && echo "all checks passed" || { echo "$fails check(s) failed"; exit 1; }
