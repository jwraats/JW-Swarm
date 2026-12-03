# Deploying JW Swarm

This folder has everything needed to run a JW Swarm fleet for real:

| Path | What it is |
| --- | --- |
| [`haproxy/haproxy.cfg`](haproxy/haproxy.cfg) | Public front end: TLS, mTLS for node tunnels, route allowlist, rate limits. |
| [`fleet-manager.env.example`](fleet-manager.env.example) | Fleet Manager settings and secrets, read by its systemd unit. |
| [`certs/make-ca.sh`](certs/make-ca.sh) | Creates the private CA that signs node client certificates. |
| [`certs/make-node-cert.sh`](certs/make-node-cert.sh) | Issues one node certificate by hand (enrollment is the easier path). |
| [`certs/make-server-cert.sh`](certs/make-server-cert.sh) | Server certificate from the private CA, for private networks and testing. |
| [`smoke-test.sh`](smoke-test.sh) | Checks a running deployment end to end through HAProxy. |
| [`e2e/run-local.sh`](e2e/run-local.sh) | The whole stack on one machine with a tiny generated model. CI runs it on every change. |

```
Opencode ──HTTPS + API key──▶ HAProxy :443 ──▶ Fleet Manager 127.0.0.1:8080
Nodes ─────WSS + client cert─▶   (TLS, mTLS)      (OpenAI API, tunnels, earnings)
```

## 1. Server

A Linux server with a public DNS name (say `swarm.example.com`), port 443 open, and HAProxy 2.4 or newer.

```sh
sudo apt install haproxy
# Fleet Manager .deb from the GitHub release (fleet-manager-v* tag)
sudo apt install ./jw-swarm-fleet-manager_<version>_amd64.deb
```

The package installs `/usr/bin/jw-swarm-fleet-manager`, the catalog at `/etc/jw-swarm/models.toml` and the `jw-swarm-fleet-manager` systemd unit (not yet enabled).

## 2. Certificates

**Public server certificate.** Use Let's Encrypt and give HAProxy the chain and key in one file:

```sh
sudo certbot certonly --standalone -d swarm.example.com
cat /etc/letsencrypt/live/swarm.example.com/{fullchain,privkey}.pem \
  | sudo tee /etc/jw-swarm/server.pem >/dev/null
sudo chmod 600 /etc/jw-swarm/server.pem
```

Add a certbot deploy hook that rebuilds `server.pem` and runs `systemctl reload haproxy` so renewals are picked up. On a private network without a public name, use `certs/make-server-cert.sh <host>` instead and give clients `ca.crt` to trust.

**Node CA.** Once, on the server:

```sh
sudo deploy/certs/make-ca.sh /etc/jw-swarm/ca
```

`ca.crt` goes to HAProxy and every node. `ca.key` signs node certificates: keep it root-only (or offline if you only issue certificates by hand).

## 3. Fleet Manager settings

```sh
sudo cp deploy/fleet-manager.env.example /etc/jw-swarm/fleet-manager.env
sudo chmod 600 /etc/jw-swarm/fleet-manager.env
openssl rand -hex 32   # once for each client API key, and once for the admin token
sudoedit /etc/jw-swarm/fleet-manager.env
```

| Variable | Purpose |
| --- | --- |
| `JW_BIND` | Keep at `127.0.0.1:8080`. Only HAProxy talks to the Fleet Manager. |
| `JW_API_KEYS` / `JW_API_KEYS_FILE` | Client keys for `/v1`. Clients send `Authorization: Bearer <key>`. Without keys `/v1` is open (a warning is logged). |
| `JW_ADMIN_TOKEN` | Bearer token for `/admin/*` and enrollment token management. Without it the admin API is off. |
| `JW_NODE_IDENTITY_HEADER` | `X-Node-CN`. HAProxy fills it from the verified client certificate, and a node can then only register under its own certificate's name. |
| `JW_ENROLL_*` | Self-service enrollment, below. |

### Optional: self-service enrollment

Enrollment lets a node generate its key locally and get it signed with a one-time token. The unit runs as a dynamic user that cannot read `/etc/jw-swarm/ca/ca.key`, so hand the key over as a systemd credential:

```sh
sudo systemctl edit jw-swarm-fleet-manager
```

```ini
[Service]
LoadCredential=ca.key:/etc/jw-swarm/ca/ca.key
Environment=JW_ENROLL_ENABLE=true
Environment=JW_ENROLL_CA_KEY=%d/ca.key
```

## 4. Start

```sh
sudo cp deploy/haproxy/haproxy.cfg /etc/haproxy/haproxy.cfg
sudo haproxy -c -f /etc/haproxy/haproxy.cfg
sudo systemctl enable --now jw-swarm-fleet-manager
sudo systemctl reload haproxy
```

## 5. Add nodes

With enrollment enabled, create a token for each node:

```sh
curl -sS -X POST https://swarm.example.com/admin/enrollment/tokens \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  -d '{"node_id":"gpu-box-01","ttl_seconds":3600}'
```

Then on the node:

- Linux: `sudo jw-swarm-node enroll --base-url https://swarm.example.com --node-id gpu-box-01 --token <token>`
- Windows: `JwSwarmNode.exe enroll --base-url https://swarm.example.com --node-id gpu-box-01 --token <token>`
- macOS: paste the token in the app's configuration window and click **Enroll Node (Token)**, or use `enroll-node.sh`. Without enrollment, run `certs/make-node-cert.sh gpu-box-01` and copy the `.pem` and `ca.crt` to the node.

The node id in the node's config must equal the certificate's CN.

## 6. Check it

```sh
BASE_URL=https://swarm.example.com API_KEY=<client key> ADMIN_TOKEN=<admin token> \
NODE_PEM=gpu-box-01.pem MODEL=qwen3-coder deploy/smoke-test.sh
```

It checks health, that unknown paths, missing keys and missing client certificates are refused, that a spoofed `X-Node-CN` header is ignored, and with `MODEL` set it runs a chat completion.

## 7. Point Opencode at it

In `opencode.json`:

```json
{
  "provider": {
    "jw-swarm": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "JW Swarm",
      "options": {
        "baseURL": "https://swarm.example.com/v1",
        "apiKey": "{env:JW_SWARM_API_KEY}"
      },
      "models": { "qwen3-coder": { "name": "Qwen3 Coder" } }
    }
  }
}
```

## Operations

- **Logs:** `journalctl -u jw-swarm-fleet-manager -f`, `journalctl -u haproxy -f`.
- **Catalog changes:** edit `/etc/jw-swarm/models.toml`, then `systemctl restart jw-swarm-fleet-manager`. Nodes reconnect on their own.
- **Backup:** `/var/lib/jw-swarm/fleet.db` holds node identities and the earnings ledger.
- **Revoke a node:** keep a CRL for the CA (`openssl ca -gencrl`) and add `crl-file /etc/jw-swarm/ca/crl.pem` to the `bind` line, then reload HAProxy. Enrolled certificates also expire after `JW_ENROLL_CERT_DAYS` (30 by default).
- **Rotate API keys:** with `JW_API_KEYS_FILE`, add the new key, restart, move clients over, remove the old key, restart.

## Local run-through

`deploy/e2e/run-local.sh` builds the whole chain on one machine: a fresh CA, server and node certificates, HAProxy on `localhost:8443`, the Fleet Manager, and a Linux node that downloads, verifies and runs a tiny generated GGUF model on llama.cpp. It finishes with `smoke-test.sh`. It needs `haproxy`, `openssl`, `pip install gguf numpy`, and `cargo build` in `jw-swarm-fleet-manager` and `jw-swarm-nodes/linux`.
