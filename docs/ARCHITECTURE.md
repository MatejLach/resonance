# Workspace Architecture, Deployment Modes & Configuration

Resonance separates audio playback, library/state management, user interfaces, network DAC endpoints, P2P collaboration, and third-party extensions into distinct crates and binaries communicating over versioned v1 APIs and a sandboxed WebAssembly ABI. That decoupling lets the same codebase run as a single desktop app, a headless server with remote clients, or a multi-room distributed setup without duplicating logic or pulling graphics or P2P dependencies into headless components.

---

## Architecture Overview

```mermaid
flowchart LR
    subgraph Clients["Clients & Controllers"]
        GUI["resonance (Desktop GUI)\nGPUI + optional local DAC"]
        CLI["resonance-cli"]
        ThirdParty["Third-Party Clients\n(OpenAPI v1)"]
    end

    subgraph Core["Resonance Core (resonance-server or embedded)"]
        API["REST /api/v1/* & WS /api/v1/events"]
        Stream["HTTP Audio Streams\n/stream/track/*"]
        Playback["PlaybackManager & Zone Groups"]
        Library["Library, SQLite/FTS5, Discover"]
        Plugins["WASM Sandbox (ABI v1)\nSources · Renderers · DSP · Metadata · Discover · Observer"]
    end

    subgraph Outputs["Audio Outputs"]
        LocalDAC["Local Exclusive DAC\nALSA · CoreAudio · WASAPI"]
        Bridge["resonance-bridge\nBridge API v1 + RASP (UDP 8766 / TCP 8768) + mDNS"]
        OpenNet["Open-Protocol Streamers\nSlimProto · UPnP/OpenHome · MPD"]
        PluginOut["Output Plugins\nSonos · Cast · AirPlay"]
    end

    Rooms["resonance-rooms\n(iroh QUIC P2P Companion)"]

    GUI <-->|REST + WS| API
    CLI <-->|REST| API
    ThirdParty <-->|REST + WS| API
    Rooms <-->|REST + WS| API

    Playback --> LocalDAC
    Playback <-->|Bridge API v1 + RASP| Bridge
    Playback --> OpenNet
    Playback --> Plugins
    Plugins --> PluginOut
    Stream -.->|Lossless PCM / Original Bytes| OpenNet
    Stream -.->|Lossless PCM / Original Bytes| PluginOut
    Stream -.->|Local Playback| GUI
```

---

## Deployment Modes & Companions

At the heart of every Resonance setup is the **server** — the engine that holds your music library and search index, artwork cache, playlists, installed plugins, per-zone DSP settings, and all of your audio endpoint and zone configurations. It discovers local DACs and network streamers, manages playback queues, and streams bit-perfect audio to each zone.

You can run that server either **embedded inside the desktop app** (All-in-One) or **separately on an always-on machine** (Headless Server) and connect to it from one or more desktop, CLI, or third-party clients.

### 1. All-in-One Desktop (`resonance`)
Built with the default `embedded-server` feature, the `resonance` binary starts an in-process server alongside the GPU-accelerated desktop interface. It plays directly to a connected USB/PCIe DAC or to streamers on your network (SlimProto, UPnP/OpenHome, MPD, Resonance Bridge, and output plugins). The UI talks to the embedded server over the same local HTTP/WebSocket API as remote clients, keeping behavior identical across modes.

### 2. Headless Server + Remote Clients (`resonance-server` + `resonance` / `resonance-cli`)
Running `resonance-server` separately on a NAS, home server, mini-PC, or Raspberry Pi keeps your library, playlists, plugins, and zone setup online around the clock — with zero graphics dependencies. Playback to network streamers and `resonance-bridge` DACs keeps going even when your laptop is closed or asleep, heavy library scans stay on the server machine, and every desktop, CLI, or third-party client shares the exact same library and multi-room state without rescanning or syncing databases.

Desktop machines can connect using either the all-in-one binary (`resonance --connect http://<host>:8765`) or the lightweight GUI-only build (`cargo build --release -p resonance-gui --no-default-features`, without embedded server or SQLite) while still keeping direct exclusive DAC playback on the client machine.

- **Network access model**: `/stream/*` and raw `GET`/`HEAD /api/v1/artwork/{id}` (excluding `/palette`) stay reachable on the LAN so HTTP-pulling network streamers (UPnP/OpenHome, SlimProto, MPD Direct, Cast, Sonos) can fetch audio and cover art without Bearer tokens (`resonance-bridge` never pulls HTTP streams; Resonance Core pushes PCM inbound over RASP TCP `8768`). Control endpoints (`/api/v1/*` and `/api/v1/events`) default to loopback-only until `server.enable_lan_api = true` is set in `config.toml`, and support optional `server.auth_token` Bearer authentication (`/api/v1/health` remains exempt from Bearer token checks for health probes).

### 3. Dedicated Network DAC Endpoints (`resonance-bridge` & Volumio Plugin)
`resonance-bridge` is a lightweight headless daemon (`resonance-bridge` + `resonance-audio`, zero GUI and zero SQLite) designed for Raspberry Pis, Volumio 4 players (via [`packaging/volumio-resonance-bridge/`](../packaging/volumio-resonance-bridge/README.md)), or secondary hosts attached to USB/I2S/S/PDIF DACs. It advertises itself via mDNS (`_resonance-bridge._tcp.local.`), exposes the 4-route Bridge HTTP API v1 ([`bridge-openapi.yaml`](./api/bridge-openapi.yaml)) for discovery/inspection/stop, and streams both solo and grouped audio natively over **RASP (Resonance Audio Synchronization Protocol)** via `8766/udp` (binary `RCLK` clock discipline) and `8768/tcp` (sample-indexed PCM + telemetry) for sub-millisecond multi-room sync and gapless playback (see [`BRIDGE.md`](./BRIDGE.md) for deployment and [`RASP_PROTOCOL.md`](./api/RASP_PROTOCOL.md) for the wire specification).

### 4. Collaborative Playlist Rooms Companion (`resonance-rooms`)
`resonance-rooms` runs as an optional standalone companion daemon alongside your Resonance server — on the NAS/home server when using headless mode (so rooms stay online 24/7 and sync over loopback `127.0.0.1:8765` while every remote GUI/CLI client sees the resulting server-side playlists automatically), or on the same desktop machine in All-in-One mode. Keeping `iroh` QUIC P2P networking, Ed25519 identities, encrypted CRDT state, and relay handling in a separate process keeps P2P transport dependencies completely out of Resonance Core and the desktop GUI. The companion synchronizes metadata-only playlists with peers over `/resonance/rooms/1` and talks to `resonance-server` strictly over `/api/v1/*` and `/api/v1/events` (see [`ROOMS.md`](./ROOMS.md)).

### 5. Isolated WebAssembly Plugins (`resonance-plugins`)
Optional per-zone DSP (parametric EQ, convolution, upsampling, crossfeed, software volume), third-party music servers (Subsonic/OpenSubsonic, Jellyfin, Emby, Plex), proprietary output protocols (Sonos, Google Cast, AirPlay), metadata providers (Wikipedia), discovery sources (Mastodon), and playback observers (Last.fm) run inside a fuel-metered, WASI-free WebAssembly sandbox (`wasmi`) against Plugin ABI v1. Core playback stays strictly bit-perfect by default and free of proprietary protocol or DSP code (see [`PLUGINS.md`](./PLUGINS.md)).

---

## Crates & Binaries

| Path | Type | Responsibility |
|---|---|---|
| `crates/resonance-core` | lib | Domain models, `BitPerfectPolicy`, `SignalPath`, `ResonanceConfig`, API/ABI version metadata, WebSocket `ServerEvent` |
| `crates/resonance-db` | lib | SQLite + WAL migrations, FTS5 search index (`search_index_map` + pre-sliced CTE pagination), Focus queries, playlists, discovery telemetry, `library_version` cache invalidation, artwork & metadata cache |
| `crates/resonance-library` | lib | Lossless metadata scanner (`lofty` + `symphonia`), serialized SMB/NFS mounting, two-pass batched M3U8 import, LRCLIB/MusicBrainz enrichment, local audio analysis, 60-second single-flight Discover cache, and blended acoustic + Discover Autoplay recommendations |
| `crates/resonance-audio` | lib | Pure-integer decoder, exclusive hardware backends (ALSA, CoreAudio, WASAPI), optional `AudioDspPipeline` (`dsp.rs`), RASP continuous-clock hardware engine (`rasp_sink` with deferred silence pre-roll, sample-exact splicing, and follower Micro-ASRC PLL), frame-aligned lock-free SPSC `PcmRingBuffer`, `ProgressiveMediaSource` streaming, lossless WAV unpacker, acoustic-aligned passive `MeterAnalyzer` |
| `crates/resonance-protocol` | lib | `Renderer`, `SyncGroupDomain`, and `ProtocolPlugin` traits, stream format negotiation, RASP binary UDP clock sync (`RCLK` + 2-state Kalman) & TCP PCM/telemetry framing (`rasp`) |
| `crates/resonance-upnp` | lib | SSDP discovery, DIDL-Lite, UPnP AV, and OpenHome renderers |
| `crates/resonance-renderers` | lib | Pure-Rust mDNS/DNS-SD, SlimProto (Squeezelite), MPD Direct, `resonance-bridge` HTTP client, and RASP UDP clock / binary TCP client (`rasp_client`) |
| `crates/resonance-plugins` | lib | Isolated WebAssembly (`.rplugin`) runtime (`wasmi`), host allowlist + DNS-rebinding guard, per-zone DSP chains, source/renderer/metadata/discover/observer plugin bridges |
| `crates/resonance-plugin-sdk` | lib | Rust SDK (`wasm32-unknown-unknown`) for building `.rplugin` packages |
| `crates/resonance-bridge` | lib + bin | Standalone headless network DAC endpoint daemon with Bridge API v1, RASP UDP clock + TCP binary PCM servers, `--device` filtering, mDNS advertisement, and VU telemetry |
| `crates/resonance-rooms` | lib + bin | Standalone peer-to-peer collaborative playlist companion daemon (`iroh` QUIC with strict `X25519MLKEM768` PQ transport and delta CRDT sync) |
| `crates/resonance-playback` | lib | Multi-zone `PlaybackManager`, solo `RaspBridgeRenderer` & `PlaybackClockEstimator` (`sync.rs` + companion MPD VU tracking), strict hardware-synchronized grouping via RASP (`rasp_group`) and native ecosystem bonding (Sonos `x-rincon:`), server-side queues, per-zone Autoplay continuation, gapless preload, and playback stall/EOF recovery |
| `crates/resonance-server` | lib + bin | Embeddable and standalone Axum REST + WebSocket API v1 and HTTP audio streaming server |
| `crates/resonance-client` | lib | Async Rust HTTP + WebSocket client SDK (Core + Rooms companion) |
| `crates/resonance-cli` | bin | Command-line controller and diagnostics tool |
| `crates/resonance-gui` | bin (`resonance`) | GPU-accelerated desktop client (`gpui` + `gpui-kit`) with local DAC output, embedded RASP bridge for grouped client DACs, WebSocket `/api/v1/events` push + adaptive 1s/5s polling and 60ms/250ms/500ms tick scheduling, O(1) `CoverStage` carousel, and optional `embedded-server` feature |
| `plugins/` | `.rplugin` sources | Official standalone WebAssembly plugins: sources (`subsonic`, `jellyfin`, `emby`, `plex`), outputs (`sonos`, `chromecast`, `airplay`), metadata/discovery/scrobbling (`wikipedia`, `mastodon-discover`, `lastfm`), and optional DSP (`parametric-eq`, `convolution`, `upsampler`, `headphone-crossfeed`, `tone-eq`, `software-volume`) |

---

## Configuration

See [`config.example.toml`](../config.example.toml) for the complete, annotated reference of every supported `ResonanceConfig` option and its default value (validated automatically against `ResonanceConfig` in unit tests).

- **Default config path**: `~/.config/resonance/config.toml` (`/etc/resonance/config.toml` for the headless `resonance-server` systemd system service, or pass `--config /path/to/config.toml`).
- **Default runtime data**: `~/.local/share/resonance/` (SQLite database, artwork cache, installed plugins, and managed NAS mount points; `/var/lib/resonance/` when running the `resonance-server` systemd system service).
- **Dynamic state**: NAS shares, playlists, zone groups, per-zone calibration offsets, installed plugins, per-zone DSP chains, and runtime metadata/discovery settings are stored in SQLite and managed via the GUI, `resonance-cli`, or `/api/v1/*`.
- **Companion daemons**: `resonance-bridge` and `resonance-rooms` are configured via CLI flags (run `--help` on each binary for options).

---

## Common `resonance-cli` Commands

```bash
# Version and server status
resonance-cli version
resonance-cli --server http://192.168.1.50:8765 status

# Library scanning and search
resonance-cli --server http://192.168.1.50:8765 add-folder /mnt/music/flac
resonance-cli --server http://192.168.1.50:8765 scan
resonance-cli --server http://192.168.1.50:8765 albums --lossless-only
resonance-cli --server http://192.168.1.50:8765 search "Kind of Blue"

# Device discovery and manual registration
resonance-cli --server http://192.168.1.50:8765 discover
resonance-cli --server http://192.168.1.50:8765 devices
resonance-cli --server http://192.168.1.50:8765 add-device bridge://192.168.1.60:8766
resonance-cli --server http://192.168.1.50:8765 add-device mpd://192.168.1.40:6600
resonance-cli --server http://192.168.1.50:8765 add-device http://192.168.1.44:49152/description.xml

# Playback and signal path inspection
resonance-cli --server http://192.168.1.50:8765 zones
resonance-cli --server http://192.168.1.50:8765 play-album <zone-id> <album-id>
resonance-cli --server http://192.168.1.50:8765 signal-path <zone-id>
resonance-cli --server http://192.168.1.50:8765 pause <zone-id>
resonance-cli --server http://192.168.1.50:8765 resume <zone-id>
resonance-cli --server http://192.168.1.50:8765 next <zone-id>
resonance-cli --server http://192.168.1.50:8765 stop <zone-id>

# Factory reset (prompts for confirmation; never modifies user music files)
resonance --factory-reset
resonance-server --factory-reset
resonance-cli --server http://192.168.1.50:8765 factory-reset
```

*(When `server.auth_token` is configured on a remote server, pass `--token-file /path/to/token` or set `RESONANCE_AUTH_TOKEN`.)*
