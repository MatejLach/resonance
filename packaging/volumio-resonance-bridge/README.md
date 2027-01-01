# Resonance Bridge Plugin for Volumio 4

Native **RASP (Resonance Audio Synchronization Protocol)** endpoint plugin for **Volumio 4** (Debian Bookworm / Node 20).

Installing this plugin lets Resonance Core stream bit-perfect integer PCM directly to your Volumio device's ALSA DAC (`hw:X,Y`) for both solo and grouped playback — and group multiple Volumio units together or alongside USB/I2S DACs connected to `resonance-server` or other `resonance-bridge` hosts — with **sub-millisecond multi-room clock synchronization**, sample-exact scheduled starts, continuous crystal drift lock, and true gapless transitions.

---

## Why Use This Plugin Instead of Volumio's Built-In MPD / OpenHome / UPnP?

- **Solo playback**: Volumio's built-in OpenHome / MPD receivers work out of the box for single-room playback, while `resonance-bridge` adds direct RASP streaming with acoustic-aligned VU/spectrum meters, sample-exact gapless transitions, and zero on-device decoding.
- **Multi-room grouped sync**: Stock MPD / OpenHome / UPnP renderers have independent, un-disciplined DAC clocks and large opaque buffers, so grouping two Volumio players or a Volumio player + local USB DAC cannot stay phase-locked over those protocols.
- **With this plugin**: `resonance-bridge` opens Volumio's configured ALSA DAC directly (`hw:X,0`), runs binary UDP clock discipline (`8766/udp`) + sample-indexed RASP PCM (`8768/tcp`), integrates with Volumio's `CoreStateMachine` volatile mode (so Volumio's UI displays live playback state), and **releases the ALSA DAC immediately on Stop or source switch** so Volumio's built-in MPD, Spotify, AirPlay, and Web Radio continue working normally.

---

## Installation

### Option A — Install Pre-Packaged Release Archive on Volumio 4 (Recommended)

SSH into your Volumio 4 player (`ssh volumio@volumio.local`, default password `volumio`):

```bash
mkdir -p /tmp/resonance-bridge-plugin && cd /tmp/resonance-bridge-plugin
curl -fsSL -o volumio-resonance-bridge.zip \
  https://github.com/MatejLach/resonance/releases/latest/download/volumio-resonance-bridge.zip
unzip volumio-resonance-bridge.zip
volumio plugin install
```

*(Pin a specific release tag with `.../releases/download/<tag>/volumio-resonance-bridge-<tag>.zip`.)*

### Option B — Install From a Source Checkout

Copy `packaging/volumio-resonance-bridge/` to your Volumio 4 device and run:

```bash
cd /path/to/volumio-resonance-bridge
volumio plugin install
```

`install.sh` (POSIX `sh` / `dash`-safe) checks `dpkg --print-architecture` (handling Volumio 4's 32-bit `armhf` userspace on 64-bit Raspberry Pi and Volumio Rivo Plus kernels as well as `arm64` and `amd64` installs automatically). If pre-bundled binaries are not present under `bin/` (Store or source checkout install), `install.sh` downloads the pinned `resonance-bridge` release tarball and `SHA256SUMS.txt` from GitHub Releases (overridable via `RESONANCE_BRIDGE_TAG=vX.Y.Z`), verifies it with `sha256sum -c`, installs `/usr/local/bin/resonance-bridge` and `/usr/local/bin/resonance-bridge-launch`, and installs `resonance-bridge.service` managed cleanly by Volumio's plugin enable/disable lifecycle.

---

## Configuration in Volumio Web UI

Open Volumio's web interface → **Plugins → Installed Plugins → Resonance Bridge → Settings**:

| Setting | Default | Purpose |
|---|---|---|
| **Zone Name** | `<Volumio Name> (Volumio)` | Friendly zone name shown in Resonance **Devices & Zones**. |
| **Bind Active Volumio ALSA DAC Only** | `On` | Targets Volumio's active ALSA output card (`hw:X,0`) directly and follows output device changes automatically. |
| **Custom ALSA Device Override (Optional)** | *(empty)* | Optional explicit ALSA path (e.g. `hw:2,0`) if you want to pin a specific card/subdevice. |
| **Bridge HTTP & RASP Clock Port (TCP/UDP)** | `8766` | HTTP discovery/status/stop API (`TCP 8766`) and binary RASP clock sync (`UDP 8766`). |
| **RASP Binary Audio Stream Port (TCP)** | `8768` | Binary RASP sample-indexed PCM stream (`TCP 8768`). |
| **Advertise on LAN via mDNS** | `On` | Auto-discovery via `_resonance-bridge._tcp.local.` in Resonance Core. |
| **Bearer Auth Token (Optional)** | *(empty)* | Optional shared secret stored in `bridge.token` (`0600`) for authenticated registration (`bridge://<token>@<volumio-ip>:8766`). |

*(Advanced: `bind_address` defaults to `0.0.0.0` in `config.json` and can be changed directly in `/data/configuration/audio_interface/resonance_bridge/config.json` if you need to bind to a specific interface.)*

---

## Troubleshooting

- **Check service status**: `systemctl status resonance-bridge.service`
- **Inspect logs**: `journalctl -u resonance-bridge.service -f`
- **Check ALSA cards**: `aplay -l` (verify your DAC's card number matches Volumio's Playback Options → Output Device).
- **Volumio Software Volume**: If Volumio's Mixer Type is set to *Software*, set **Mixer Type → Hardware** or **None** in Volumio's Playback Options for strict bit-perfect hardware output, or specify **Custom ALSA Device Override** (`hw:<card>,0`).
