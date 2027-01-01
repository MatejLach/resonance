# Network DAC Bridge (`resonance-bridge`)

`resonance-bridge` is a lightweight, headless companion daemon that turns any Linux, macOS, or Windows machine attached to a USB, I2S, PCIe, or S/PDIF DAC into a native bit-perfect network audio endpoint for Resonance.

It has no GUI, keeps no SQLite database, performs zero on-device audio decoding, and makes no outbound HTTP requests — making it ideal for Raspberry Pis, Volumio 4 players, mini-PCs, and spare hosts sitting next to your amplifier or headphone rig.

---

## How It Works

- **Exclusive Direct-Hardware Output**: Opens local DACs directly using Linux ALSA (`hw:X,Y`), macOS CoreAudio Exclusive Hog + Integer Mode, or Windows WASAPI Exclusive Mode with fixed pass-through volume and no OS mixer or resampling.
- **Automatic Hardware Discovery**: Enumerates every attached direct-hardware DAC on startup and advertises the host on the LAN via mDNS (`_resonance-bridge._tcp.local.`, default port `8766`) so `resonance-server` discovers each DAC as a separate zone with its exact native sample rates and bit depths (up to 32-bit / 768 kHz).
- **Native RASP Audio & Sub-Millisecond Multi-Zone Sync**: Streams both solo and grouped playback natively over **RASP (Resonance Audio Synchronization Protocol)** — combining 48-byte binary UDP clock discipline (`CLOCK_MONOTONIC_RAW`, `8766/udp`), deferred hardware DMA readiness, sample-exact scheduled start splicing (`8768/tcp`), an untouched bit-perfect DAC Clock Master, continuous endpoint-local follower Micro-ASRC drift lock, sample-exact gapless transitions, and immediate ALSA/CoreAudio/WASAPI hardware release on Stop.
- **Zero Endpoint Decoding or Disk I/O**: `resonance-server` decodes audio files (and applies any optional per-zone or group DSP) once on the server and pushes sample-indexed integer PCM directly to `resonance-bridge` over RASP TCP, keeping CPU usage tiny and SD card writes at zero on Raspberry Pi and Volumio hosts.
- **Live Acoustic-Aligned VU & Spectrum Telemetry**: Captures stereo VU, 24-band spectrum, and waveform snapshots aligned to the remote DAC's live hardware delay (delivered both over RASP binary telemetry and `GET /api/v1/devices/{id}/state`).
- **Honest Signal Path & Optional Per-Zone DSP**: Solo zones and a Group Clock Master's own bridge state remain strictly bit-perfect by default (`VerifiedBitPerfect`). On a multi-room RASP group zone, Resonance honestly reports an aggregate `NonBitPerfect` verdict (`"RASP multi-room follower Micro-ASRC active (Group Clock Master remains bit-perfect)"`) while showing the Clock Master stage as `HardwareExclusive` and follower stages with active Micro-ASRC. When you attach DSP plugins (EQ, convolution, crossfeed, upsampling, or software volume) to a bridge zone or RASP group in `resonance-server`, DSP runs once on the server and `resonance-bridge` outputs the processed integer PCM directly to the DAC.

---

## Where to Run `resonance-bridge` (Deployment Scenarios)

### 1. Dedicated Headless DAC Host / Raspberry Pi (Recommended)
Run `resonance-bridge` on a quiet, low-power Raspberry Pi (`aarch64` or `armv7`), mini-PC, or fanless Linux host plugged directly into your stereo or headphone DAC, while `resonance-server` runs elsewhere on your NAS or home server:

- **Always-on endpoint**: Your DAC stays available on the network 24/7 with minimal CPU and memory overhead.
- **Zero local library state**: Your music files, SQLite database, playlists, and plugins remain on `resonance-server`.
- **Multi-DAC support**: If the host has multiple USB or I2S DACs connected, each hardware DAC is exposed as its own independently selectable zone (or filter to one card with `--device hw:X,Y`).

### 2. Volumio 4 Streamers (Official Plugin)
Install the official Volumio 4 plugin from [`packaging/volumio-resonance-bridge/`](../packaging/volumio-resonance-bridge/README.md) (or the `volumio-resonance-bridge-<tag>.zip` release archive) on any **Volumio 4** (Debian Bookworm) player:

- **Direct ALSA `hw:X,Y` bit-perfect handoff**: Reads Volumio's active ALSA output card automatically and opens it exclusively during Resonance playback.
- **Immediate DAC release**: Integrates with Volumio's `CoreStateMachine` volatile mode and closes ALSA immediately on Stop or source switch so Volumio's built-in MPD, Spotify, AirPlay, and Web Radio keep working without `Device or resource busy` errors.
- **Sub-millisecond multi-room sync**: Group multiple Volumio units together or alongside local USB DACs over RASP instead of relying on un-disciplined MPD/OpenHome clocks.

### 3. Secondary Desktop or Workstation
Run `resonance-bridge` on another Linux, macOS, or Windows computer in your home so any Resonance GUI, CLI, or third-party client can stream to the DAC attached to that machine without running a second `resonance-server`.

> **When you don't need `resonance-bridge`**: If you are sitting at a desktop computer running the `resonance` Desktop GUI (either All-in-One or Remote Client mode via `resonance --connect http://<server>:8765`), the desktop app already opens local DACs directly — and automatically starts an embedded RASP bridge (registered with Core via `POST /api/v1/devices/manual` using `bridge://<token>@<client_ip>:<port>`) when you group a client-attached DAC with other rooms. Use standalone `resonance-bridge` when you want a machine's DAC to stay reachable headlessly as a 24/7 network zone.

---

## Quick Start

### 1. Start the Bridge

```bash
# Automatic LAN discovery via mDNS (_resonance-bridge._tcp.local., HTTP/UDP 8766, RASP TCP 8768)
resonance-bridge --name "Living Room DAC" --port 8766
```

On Windows:

```powershell
.\resonance-bridge.exe --name "Desktop DAC" --port 8766
```

### 2. Connect from Resonance

- **Automatic discovery (same LAN)**: Enabled by default (`protocols.enable_resonance_bridge = true` in `config.toml`). Within seconds — or immediately after clicking **Discover LAN Devices** in **Settings → Devices & Zones** (or running `resonance-cli discover`) — every DAC on the bridge appears as a selectable output zone marked with **RASP**.
- **Manual registration (across VLANs, or with Bearer auth)**: Register the bridge using the `bridge://` URI scheme in **Settings → Devices & Zones**, `resonance-cli`, or `protocols.manual_devices` in `config.toml`:

```bash
# Without authentication
resonance-cli add-device bridge://192.168.1.60:8766

# With Bearer token authentication
resonance-cli add-device bridge://your-secret-token@192.168.1.60:8766
```

To make a manual bridge persistent across server restarts, add the URI to `config.toml`:

```toml
[protocols]
manual_devices = [
    "bridge://192.168.1.60:8766",
]
```

### 3. CLI Options & Environment Variables

| Option / Variable | Default | Description |
|---|---|---|
| `--name <NAME>` | `$HOSTNAME DAC Bridge` (fallback `Resonance-Bridge DAC Bridge`) | Friendly name shown in Resonance **Devices & Zones** and mDNS discovery. Derived from the `HOSTNAME` environment variable when omitted. |
| `--id <ID>` | `rb-<sanitized $HOSTNAME>` (fallback `rb-resonance-bridge`) | Explicit unique bridge identifier (used for mDNS TXT `id` and API identity). |
| `--bind <ADDR>` | `0.0.0.0` | Network interface address to listen on. |
| `--port <PORT>` | `8766` | HTTP discovery/status/stop port (`TCP`) and RASP binary clock sync port (`UDP`). Pass `0` for OS-assigned ephemeral HTTP, UDP clock, and (unless `--rasp-port` is explicit) TCP RASP audio ports. If the UDP clock port is already in use, it automatically falls back to an ephemeral port advertised via `/api/v1/info` and mDNS TXT. |
| `--rasp-port <PORT>` | `8768` (or `0` when `--port 0`) | RASP binary sample-indexed PCM & telemetry TCP port (pass `0` for ephemeral; falls back to an ephemeral port if the configured port is busy). |
| `--device <PATH>` | *(all DACs)* | Expose only hardware outputs matching case-insensitively by `hw_device_path` (e.g. `hw:1,0`), native device ID, sanitized bridge ID, or bare numeric ALSA card index (e.g. `1` → `hw:1,*`). If no local DAC matches the filter, `resonance-bridge` logs a warning and falls back to exposing all detected devices. |
| `--token-file <PATH>` | *(none)* | Read the optional Bearer authentication token from a file (recommended over `--token`). An empty/whitespace-only file explicitly disables authentication. |
| `RESONANCE_BRIDGE_TOKEN` | *(unset)* | Environment variable supplying the optional Bearer authentication token. |
| `--token <TOKEN>` | *(none)* | Pass the Bearer token inline (prefer `RESONANCE_BRIDGE_TOKEN` or `--token-file` to keep secrets out of process listings). Passing `--token ""` explicitly disables authentication without falling back to `RESONANCE_BRIDGE_TOKEN`. |
| `--no-mdns` | `false` | Disable automatic `_resonance-bridge._tcp` LAN advertisement (use with manual `bridge://` registration). |
| `--version` / `--help` | — | Print version/license information or CLI usage. |

Precedence for the Bearer token is `--token-file`, then `--token`, then `RESONANCE_BRIDGE_TOKEN`. When a higher-precedence flag (`--token-file` or `--token`) is provided with empty/whitespace content, authentication is explicitly disabled rather than falling through to `RESONANCE_BRIDGE_TOKEN`.

---

## Running as a Background Service

### Linux (`systemd`)

#### Dedicated Headless Host (System Service — Recommended)

If you installed the `resonance-bridge` Arch package (or copied [`packaging/arch/resonance-bridge/resonance-bridge.service`](../packaging/arch/resonance-bridge/resonance-bridge.service) to `/etc/systemd/system/`):

```bash
sudo systemctl enable --now resonance-bridge.service
journalctl -u resonance-bridge.service -f
```

The system unit runs with `DynamicUser=yes`, `SupplementaryGroups=audio`, `ProtectSystem=strict`, `ProtectHome=true`, and optional `EnvironmentFile=-/etc/resonance/bridge.env`. To customize the friendly name, ports, or token file without editing the vendor unit, create a drop-in override:

```bash
sudo systemctl edit resonance-bridge.service
```

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/resonance-bridge --name "Living Room DAC" --bind 0.0.0.0 --port 8766 --rasp-port 8768 --token-file /etc/resonance/bridge.token
```

Ensure `/etc/resonance/bridge.token` is readable by the service (or place `RESONANCE_BRIDGE_TOKEN=...` in `/etc/resonance/bridge.env` with mode `0600`), then reload:

```bash
sudo systemctl restart resonance-bridge.service
```

#### Desktop / Logged-In User (`systemd --user`)

```bash
# Optional: store a bearer token in ~/.config/resonance/bridge.env
mkdir -p ~/.config/resonance
printf 'RESONANCE_BRIDGE_TOKEN=replace-with-random-secret\n' > ~/.config/resonance/bridge.env
chmod 600 ~/.config/resonance/bridge.env

systemctl --user enable --now resonance-bridge.service
```

### macOS & Windows

- **macOS**: If Gatekeeper blocks an unsigned release binary, clear quarantine with `xattr -d com.apple.quarantine ./resonance-bridge`. Run it in a terminal or register a `launchd` agent (`~/Library/LaunchAgents/`) to start automatically at login.
- **Windows**: Extract `resonance-bridge-<tag>-windows-x86_64.zip` and run `resonance-bridge.exe` from PowerShell, a Startup shortcut, or Task Scheduler. Allow private-network access if Windows Defender Firewall prompts on first launch.

---

## Platform Audio Setup, Networking & Troubleshooting

### Hardware Audio Checklist

See [Audio Output, Protocols & Zone Grouping](./AUDIO_AND_PROTOCOLS.md) for detailed OS audio configuration. In short:

- **Linux (ALSA)**: The user running `resonance-bridge` must belong to the `audio` group (`sudo usermod -aG audio $USER`), and PipeWire/PulseAudio must not hold the DAC open (set the DAC's profile to **Off** in `pavucontrol` or `wpctl`, or run on a headless host without a desktop audio daemon). Check available hardware devices with `aplay -l`.
- **macOS (CoreAudio)**: Exclusive Hog Mode and native integer physical formats are negotiated automatically; close other applications holding exclusive access to the same DAC.
- **Windows (WASAPI)**: Ensure **Allow applications to take exclusive control of this device** is enabled in the DAC's Windows Sound Properties (**Advanced** tab).

### Hot-Plugging USB DACs

`resonance-bridge` enumerates attached local hardware DACs when it starts. If you connect a new USB DAC (or power on a DAC that only enumerates over USB when switched on), restart `resonance-bridge` so it picks up the device and reports its capabilities to `resonance-server`.

### Firewall & Network Ports

| Direction | Port / Protocol | Purpose |
|---|---|---|
| `resonance-server` → `resonance-bridge` | `TCP 8766` (or custom `--port`) | Bridge HTTP v1 discovery, device inspection, status, and stop API (`/api/v1/*`) |
| `resonance-server` ↔ `resonance-bridge` | `UDP 8766` (same port as `--port`) | RASP 48-byte binary clock discipline packets (`RCLK`, DSCP EF) |
| `resonance-server` ↔ `resonance-bridge` | `TCP 8768` (or custom `--rasp-port`) | RASP binary sample-indexed integer PCM audio, transport control, and live telemetry |
| LAN multicast (optional) | `UDP 5353` | mDNS discovery (`_resonance-bridge._tcp.local.`); not required when registering manually with `bridge://` |

### Logging

Control log verbosity with `RUST_LOG` (defaults to `info,resonance_bridge=debug`):

```bash
RUST_LOG=info,resonance_bridge=debug,resonance_audio=debug resonance-bridge --name "Studio DAC"
```

---

## Security & Authentication

- **Optional Bearer Token**: When configured via `--token-file`, `RESONANCE_BRIDGE_TOKEN`, or `--token`, every `/api/v1/*` HTTP route requires `Authorization: Bearer <token>` verified with a constant-time BLAKE3 digest comparison (returning `401 Unauthorized` with `WWW-Authenticate: Bearer` on failure), RASP UDP clock exchanges carry a keyed BLAKE3 authentication tag, and RASP TCP sessions require matching BLAKE3 handshake verification.
- **Cross-Origin Request Protection**: HTTP requests carrying an `Origin` header that does not match `Host` (except loopback `Origin` against a loopback `Host`) are rejected with `403 Forbidden`, preventing malicious web pages in a browser from commanding LAN bridge endpoints.
- **Zero Outbound Network Requests**: `resonance-bridge` never fetches remote URLs or writes audio to disk; all PCM arrives exclusively over authenticated inbound RASP connections from `resonance-server`.
- **Private / Non-Advertised Mode**: Combine `--token-file` with `--no-mdns` when deploying on a shared network and register the bridge explicitly via `bridge://<token>@<host>:8766`.

---

## Bridge HTTP API v1 (Default Port `8766`)

`resonance-bridge` exposes the minimal 4-route Bridge HTTP API v1 (full OpenAPI 3.1 schema in [`bridge-openapi.yaml`](./api/bridge-openapi.yaml) / [`bridge-openapi.json`](./api/bridge-openapi.json)), while all audio streaming, scheduled starts, pause/resume/seek, gapless transitions, and clock synchronization run over RASP (`8766/udp` + `8768/tcp`):

| Method & Path | Description |
|---|---|
| `GET /api/v1/info` | Bridge ID, friendly name, version, `api_version`, platform (`os/arch`), attached DAC count, and required RASP `rasp_clock_port` / `rasp_audio_port` |
| `GET /api/v1/devices` | List attached local hardware DACs with `hw_device_path` and exact native sample-rate / bit-depth capabilities |
| `GET /api/v1/devices/{id}/state` | Read-only live transport state, acoustic playback position, track duration, hardware delay (`hw_delay_ms`), stereo VU / spectrum meters, and verified Signal Path |
| `POST /api/v1/devices/{id}/stop` | Immediately stop any active RASP stream and release the exclusive hardware DAC handle (used for clean source handoff by Volumio 4 and companion controllers) |

For developers implementing a custom native bridge endpoint, see the [RASP v1 Binary Wire Protocol Specification](./api/RASP_PROTOCOL.md) (packet byte layouts, opcodes, BLAKE3 authentication digests, telemetry frames, and session lifecycle) alongside [`bridge-openapi.yaml`](./api/bridge-openapi.yaml) in Developer Documentation.
