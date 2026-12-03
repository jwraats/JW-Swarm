# JW Swarm Node — Linux Guide

The Linux node is a Rust CLI (`jw-swarm-node`) that runs as a **systemd** service.
It connects outbound to the Fleet Manager over WSS + mTLS, downloads and verifies
catalog models (GGUF), and serves real inference through an embedded
**llama.cpp** backend (via the `llama-cpp-2` crate).

## Architecture

```
┌─────────────┐         WSS+mTLS          ┌──────────────────────┐
│  Fleet Mgr  │ ◄───────────────────────► │   jw-swarm-node      │
│  (server)   │    Catalog, prompts       │   (Linux host)       │
│             │    heartbeats, responses  │                      │
│             │                           │  ┌─── config.toml ──┐│
│             │                           │  │ node_id, fleet   ││
└─────────────┘                           │  │ cert, CA, models ││
                                          │  └──────────┬───────┘│
                                          │             │         │
                                          │  ┌──────────▼───────┐│
                                          │  │  model directory  ││
                                          │  │  (downloaded +    ││
                                          │  │   sha256-verified)││
                                          │  └───────────────────┘│
                                          │                       │
                                          │  ┌─ llama.cpp backend┐│
                                          │  │ (real inference,  ││
                                          │  │  LRU model cache) ││
                                          │  └──────────────────┘ │
                                          └──────────────────────┘
```

## Prerequisites

- **Linux x86_64**. The packaged build uses **Vulkan**, so it runs on NVIDIA,
  AMD and Intel GPUs with a Vulkan driver (`vulkaninfo --summary` should list
  your GPU). Install `mesa-vulkan-drivers` for AMD/Intel, or the NVIDIA driver.
  Without a GPU it falls back to the CPU.
  - NVIDIA metrics come from `nvidia-smi`; AMD and Intel metrics come from
    `/sys/class/drm`.
- Network egress to the Fleet Manager on port 443 (WSS).
- To build from source: Rust toolchain (<https://rustup.rs>), plus **cmake**,
  `clang` and a C/C++ toolchain (`build-essential`). The `llama-cpp-2` crate
  compiles llama.cpp during the build. The Vulkan feature also needs
  `libvulkan-dev glslc spirv-headers`.

## 1. Install

### Option A — Debian package

Download the `.deb` from the GitHub release (built by CI):

```sh
sudo apt install ./jw-swarm-node_<version>_amd64.deb
```

This installs the binary to `/usr/bin/jw-swarm-node` and creates a disabled
systemd unit `jw-swarm-node.service` (see [service file](packaging/debian/jw-swarm-node.service)).

### Option B — Build from source

```sh
git clone https://github.com/jwraats/JW-Swarm.git
cd JW-Swarm/jw-swarm-nodes/linux
cargo build --release --features vulkan   # same as the .deb
# binary: target/release/jw-swarm-node
```

Other GPU backends (pick one):

| Feature   | Needs                                 | Use for                         |
| --------- | ------------------------------------- | ------------------------------- |
| `vulkan`  | Vulkan SDK headers, `glslc`           | Any GPU (default for packages)  |
| `cuda`    | CUDA toolkit (`nvcc`)                 | Best speed on NVIDIA            |
| `rocm`    | ROCm / HIP SDK                        | Best speed on AMD               |
| _(none)_  | nothing extra                         | CPU only                        |

To package your own build as a `.deb`: `cargo deb -- --features cuda`.

## 2. Configure mTLS Certificates

The Fleet Manager operator must issue each node a **client certificate** and a
**CA certificate**. See the [Fleet Manager Setup Guide](../../jw-swarm-fleet-manager/SETUP.md#7-mtls-certificates) for how to generate them.

Place the certificates on the host:

```sh
sudo mkdir -p /etc/jw-swarm-node

# node.pem — the combined client cert + private key (PEM format)
sudo cp node.pem  /etc/jw-swarm-node/node.pem

# ca.crt — the CA public key that signed the cert
sudo cp ca.crt    /etc/jw-swarm-node/ca.crt

# Only the node user (or root) should be able to read the key
sudo chmod 600 /etc/jw-swarm-node/node.pem
sudo chmod 644 /etc/jw-swarm-node/ca.crt
```

### Optional: bootstrap enrollment via CLI (recommended)

If Fleet Manager bootstrap enrollment is enabled, you can enroll without manually copying PEM files:

```sh
jw-swarm-node enroll \
  --base-url https://swarm.example.com \
  --node-id node-linux-01 \
  --token '<one-time-token-from-operator>' \
  --out-dir /etc/jw-swarm-node
```

This command:

- Generates a local private key and CSR.
- Downloads `ca.crt` from `/bootstrap/ca.crt`.
- Exchanges token + CSR at `/bootstrap/enroll`.
- Writes `node.pem` and updates config with `fleet_url`, `node_cert`, and `ca_cert`.

## 3. Configure the Node

The node uses a TOML config file with environment variable overrides.

### Configuration file location

| File            | Default path                                  | Override env var    |
| --------------- | --------------------------------------------- | ------------------- |
| Config file     | `~/.config/jw-swarm-node/config.toml`         | `JW_CONFIG_DIR`     |
| Data directory  | `~/.local/share/jw-swarm-node/`               | `JW_DATA_DIR`       |
| Model storage   | `~/.local/share/jw-swarm-node/models/<alias>/` | _(via data dir)_    |

### Auto-generation

On first run, if the config file doesn't exist, the node auto-generates it:

- Unique `node_id` (UUID v4)
- Default `node_cert` / `ca_cert` paths (`/etc/jw-swarm-node/`)
- Default limits: `gpu_power_pct = 100`, `memory_limit_mb = 24000`,
  `max_context = 8192`, all layers on the GPU
- Empty `selected_models` (= download all catalog models for this GPU vendor)
- `fleet_url` from `JW_FLEET_URL` env var (default: `wss://localhost/node/connect`)

> The backend enforces `memory_limit_mb`: a model whose downloaded artifact
> exceeds the budget is never advertised as ready, and only one model is active
> at a time (the node swaps models on demand).

### Environment variables

| Variable        | Config key          | Purpose                                                    |
| --------------- | ------------------- | ---------------------------------------------------------- |
| `JW_FLEET_URL`  | `fleet_url`         | WSS endpoint of the HAProxy public entry point             |
| `JW_NODE_CERT`  | `node_cert`         | Path to PEM file with client cert + private key            |
| `JW_CA_CERT`    | `ca_cert`           | Path to CA certificate                                     |
| `JW_CONFIG_DIR` | _(path base)_       | Override the config file parent directory                  |
| `JW_DATA_DIR`   | _(path base)_       | Override the model / data storage parent directory         |
| `RUST_LOG`      | _(logging)_         | Log level (`error`, `warn`, `info`, `debug`)               |

### Model selection

In the config `[selected_models]` list:

- `["qwen3-coder", "llama3-8b"]` → download only these aliases
- `[]` (empty) → download **all** models the Fleet Manager resolves for this GPU vendor
- Aliases must match catalog aliases defined in the Fleet Manager's `models.toml`

Each model is downloaded from the vendor-specific `download_url`, verified by `sha256`, and stored in the model data directory.

If the config file exists but cannot be parsed, the node exits with an error
instead of overwriting it.

### Limits

```toml
[limits]
gpu_power_pct = 100     # 1-100: lower values pace token generation to use less GPU
memory_limit_mb = 24000 # largest model (file size) the node will load
# gpu_layers = 20       # layers to offload; omit for all, 0 for CPU only
max_context = 8192      # context window per request, capped by the model
```

A bigger `max_context` needs more memory for the KV cache. A prompt that does
not fit the context fails with an error; a reply that runs out of room stops
with `finish_reason = "length"`.

### Schedule

```toml
[schedule]
awake_from = "08:00"   # local time, HH:MM
awake_until = "23:00"  # may wrap past midnight, e.g. 22:00 to 06:00
```

Empty values mean always awake. When the window closes the node reports
`draining`, finishes the requests it is serving, then reports `asleep` and gets
no new work until the window opens again.

## 4. Run the Node

### As a systemd service (recommended)

Use the packaged systemd unit with a drop-in to set your environment:

```sh
sudo systemctl edit jw-swarm-node
```

Add under `[Service]`:

```ini
Environment=JW_FLEET_URL=wss://swarm.example.com/node/connect
Environment=JW_NODE_CERT=/etc/jw-swarm-node/node.pem
Environment=JW_CA_CERT=/etc/jw-swarm-node/ca.crt
Environment=RUST_LOG=info
```

Then enable and start:

```sh
sudo systemctl enable --now jw-swarm-node          # start + enable on boot
systemctl status jw-swarm-node                     # check status
journalctl -u jw-swarm-node -f                     # follow live logs
```

### Manual (development)

```sh
JW_FLEET_URL=wss://swarm.example.com/node/connect \
JW_NODE_CERT=/etc/jw-swarm-node/node.pem \
JW_CA_CERT=/etc/jw-swarm-node/ca.crt \
RUST_LOG=debug \
./target/release/jw-swarm-node
```

## 5. Verify

1. **Node starts** — look for "queued Register" in the logs, and for the
   llama.cpp device list (e.g. `Vulkan0`) that shows the GPU was found.
2. **mTLS tunnel connects** — look for "tunnel connected".
3. **Catalog received** — look for "+N models" (N catalog entries).
4. **Models downloaded** — look for "dl <alias> <size> bytes" followed by "<alias> verified".
5. **Heartbeats flowing** — GPU metrics sent every 30s.
6. **Fleet Manager sees you** — in the FM logs, look for "node <id> registered".
7. **Ready models reported** — FM logs show the node's ready model list.

On the server, verify:

```sh
# Does the Fleet Manager see the node?
curl -s -H "Authorization: Bearer $JW_ADMIN_TOKEN" http://127.0.0.1:8080/admin/nodes | jq .

# Leaderboard (empty until requests served)
curl -s -H "Authorization: Bearer $JW_ADMIN_TOKEN" http://127.0.0.1:8080/admin/leaderboard | jq .
```

## 6. Lifecycle

```
1. Startup    → load/generate config, detect GPU vendor
2. Connect    → WSS + mTLS → auto-reconnect (1s → 60s exponential backoff)
3. Register   → node identity, GPU info, limits, selected_models
4. Catalog    → request vendor-resolved catalog from FM
5. Download   → for each selected model: download → sha256 verify → mark ready
6. Heartbeat  → every 30s: GPU metrics + schedule state
7. Serve      → on PromptDispatch: stream tokens → send Done with usage
8. Reconnect  → on close/error: backoff → reconnect → re-register
```

## 7. Backend

The node runs llama.cpp in-process through the `llama-cpp-2` crate:

- One model is loaded at a time; the node swaps models on demand.
- Prompts are rendered with the chat template stored in the GGUF.
- Sampling honours `temperature`, `top_p`, `max_tokens` and `stop`.
- Several requests can be served at once (one context each).
- `gpu_power_pct` below 100 adds a pause between tokens so the GPU stays partly idle.

## 8. Troubleshooting

| Symptom                       | Likely cause                                   | Fix                                      |
| ----------------------------- | ---------------------------------------------- | ---------------------------------------- |
| "connector unavailable"       | cert or CA file missing/unreadable             | Check paths + permissions (`ls -la`)     |
| "no certificates in ..."      | PEM file malformed (no cert or key)            | Ensure cert + key are in the same file   |
| "cannot read node/CA cert"    | Path wrong or permissions block read           | `chmod 600 node.pem`, fix env var path   |
| "connect: ..." loop           | Fleet Manager unreachable / TLS mismatch       | Check `JW_FLEET_URL`, firewall, CA trust |
| "protocol versions error"     | rustls unable to set TLS 1.3                  | Ensure OpenSSL / rustls support TLS 1.3  |
| Model download fails          | `download_url` unreachable or wrong            | Check network + fleet catalog URLs       |
| sha256 mismatch              | Downloaded artifact corrupted                  | Node auto-retries; check network quality |
| "no certs in ca.crt"          | CA file is empty or wrong format               | Re-issue from the Fleet Manager operator |
| Node not seen by FM           | TLS cert mismatch (node cert not trusted)      | Verify node cert was signed by FM's CA   |
| Nothing in logs               | Log level too restrictive                      | Set `RUST_LOG=debug`                     |
| Slow, no GPU device in logs   | No Vulkan driver, or a CPU-only build          | Check `vulkaninfo --summary`; use the `.deb` or `--features vulkan` |
| Model never becomes ready     | Model file bigger than `memory_limit_mb`       | Raise the limit or pick a smaller model  |
| "invalid config" at start     | Typo in `config.toml`                          | Fix the file; the node won't overwrite it |

```sh
# Debug output
RUST_LOG=debug ./target/release/jw-swarm-node

# Check the GPU is visible to Vulkan
vulkaninfo --summary

# Check node config
cat ~/.config/jw-swarm-node/config.toml
```

## 9. Uninstall

### Debian package
```sh
sudo systemctl disable --now jw-swarm-node
sudo apt remove jw-swarm-node
# Optionally remove config / data:
sudo rm -rf /etc/jw-swarm-node/
rm -rf ~/.config/jw-swarm-node/ ~/.local/share/jw-swarm-node/
```

### Source build
```sh
rm -f ~/bin/jw-swarm-node
rm -rf ~/.config/jw-swarm-node/ ~/.local/share/jw-swarm-node/
```
