<p align="center">
  <img src="./assets/readme/resonance-wordmark-dark.svg" alt="Resonance" width="460">
</p>

**Resonance** is an audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client written in Rust for Linux, macOS, and Windows.

Designed as a network streaming protocol aware, free software player with a focus on open protocols, Resonance can run as an all-in-one desktop app or split the headless server (`resonance-server`) and desktop client across machines on your network. Splitting them lets an always-on NAS, home server, or Raspberry Pi hold your library, playlists, plugins, and zone configuration so music keeps playing to your network streamers even when your laptop is asleep or closed, while any desktop, CLI, or third-party client on the network shares the same library and rooms without duplicate scans. It plays lossless audio directly to local hardware DACs, lightweight `resonance-bridge` endpoints, and network streamers such as Volumio, Eversolo, WiiM, and Sonos, among others.

<p align="center">
  <img src="./assets/readme/hero-showcase.webp" alt="Resonance desktop interface showing DSP & Parametric EQ, Now Playing with VU meters, and Theme Studio" width="100%">
</p>

---

## Highlights

- **Bit-Perfect Audio & Hardware-Locked Multi-Room Sync**: Exclusive hardware output on Linux (ALSA `hw:X,Y`), macOS (CoreAudio Hog + Integer Mode), and Windows (WASAPI Exclusive), open-protocol LAN streaming over SlimProto, UPnP/DLNA, OpenHome, MPD, and `resonance-bridge`, plus hardware-synchronized multi-room grouping over **RASP** (local DACs, `resonance-bridge`, and the [Volumio plugin](./packaging/volumio-resonance-bridge/README.md)) and native **Sonos** hardware bonding (`x-rincon:`).
- **Optional Per-Zone DSP**: Apply 64-bit floating-point parametric EQ (with interactive curve editor and AutoEQ/REW preset import), 2-band tone EQ, FIR room and headphone convolution, headphone crossfeed, linear-phase upsampling, or software volume independently per zone — all disabled by default so reference zones remain bit-perfect.
- **Flexible Deployment**: Run all-in-one on a single machine, run `resonance-server` headlessly on a home server or NAS, connect remotely with the desktop client (including playback through DACs attached to the client machine), or deploy `resonance-bridge` on dedicated DAC hosts and Volumio 4 streamers.
- **Unified Library & Playlists**: Combines local folders, SMB/NFS NAS mounts, and media-server plugins (Subsonic/Navidrome/Gonic, Plex, Jellyfin, Emby) with FTS5 search, optional LRCLIB lyrics and MusicBrainz metadata caching, and server-side mixed-source playlists (with M3U8 and remote playlist import).
- **Collaborative Playlist Rooms**: Optional peer-to-peer companion daemon (`resonance-rooms`) for sharing live collaborative playlists across Resonance servers via metadata matching.
- **Local-First, Privacy-Preserving Discovery**: Taste analysis, recommendations, and the Discover feed run locally against your own library and listening history with no telemetry or cloud account required. Online metadata enrichment, lyrics lookup, and external discovery or scrobbling sources are strictly opt-in.
- **Native Desktop GUI**: Hardware-accelerated interface built with `gpui` and `gpui-kit`, featuring dynamic album-art backdrops, synchronized lyrics, artist/album notes, customizable themes, reorderable navigation, and selectable VU meters and visualizers.
- **Isolated WebAssembly Plugins**: Extend Resonance with sandboxed `.rplugin` packages for DSP, additional music sources, proprietary output protocols (Sonos, Google Cast, AirPlay), metadata/gallery providers (Wikipedia), discovery sources (Mastodon), and scrobblers (Last.fm).

---

## Quick Start

The official installer scripts pull **only** from official tagged GitHub releases, verify `SHA256SUMS.txt` before extracting, print the exact install paths, and ask for confirmation before writing any files.

### Linux (x86_64 / aarch64; armv7 for Bridge) & macOS (Apple Silicon) ([`scripts/install.sh`](./scripts/install.sh))

```bash
# All-in-One Desktop (Linux: ~/.local/bin; macOS: ~/Applications/Resonance.app + ~/.local/bin symlinks)
curl -fsSL https://resonance-player.org/install.sh | sh

# Headless Server + CLI (for NAS boxes, home servers, or Raspberry Pi)
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode server

# Remote Desktop Client (GUI-only, retains local DAC output)
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode gui

# Network DAC Bridge (headless endpoint)
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode bridge

# Collaborative Playlist Rooms companion
curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode rooms
```

Pass `--dry-run` to inspect the resolved release and target paths without downloading, `--version vX.Y.Z` to pin a specific tag, or `--prefix /usr/local` to change the install prefix.

### Windows PowerShell ([`scripts/install.ps1`](./scripts/install.ps1))

```powershell
# All-in-One Desktop (default: verifies & launches Resonance Windows Setup)
irm https://resonance-player.org/install.ps1 | iex

# Install a specific deployment mode (gui, server, bridge, or rooms)
$env:RESONANCE_MODE='server'; irm https://resonance-player.org/install.ps1 | iex
$env:RESONANCE_MODE='gui';    irm https://resonance-player.org/install.ps1 | iex
$env:RESONANCE_MODE='bridge'; irm https://resonance-player.org/install.ps1 | iex
$env:RESONANCE_MODE='rooms';  irm https://resonance-player.org/install.ps1 | iex
```

### Running

```bash
# All-in-One desktop app (starts an embedded server automatically)
resonance --music-dir /path/to/music

# Headless server
cp ~/.config/resonance/config.example.toml ~/.config/resonance/config.toml
resonance-server --config ~/.config/resonance/config.toml

# Remote desktop client connecting to a LAN server
resonance --connect http://192.168.1.50:8765

# Network DAC endpoint on another machine
resonance-bridge --name "Living Room DAC" --port 8766

# CLI remote control
resonance-cli --server http://192.168.1.50:8765 status
```

---

## Building from Source

Requires **Rust 1.100+** (Edition 2024).

### System Dependencies

- **Linux (Debian / Ubuntu)**:
  ```bash
  sudo apt install -y gcc g++ clang pkg-config libasound2-dev libsqlite3-dev libssl-dev \
    libfontconfig1-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libx11-xcb-dev libxcb1-dev libxcb-shape0-dev libxcb-xfixes0-dev libvulkan-dev libzstd-dev
  ```
  *(Headless `resonance-server` only needs `gcc pkg-config libasound2-dev libssl-dev libsqlite3-dev`; `resonance-bridge` only needs `gcc pkg-config libasound2-dev`.)*
- **Linux (Arch)**:
  ```bash
  sudo pacman -S --needed base-devel clang pkgconf rust alsa-lib sqlite \
    fontconfig wayland wayland-protocols libxkbcommon libxkbcommon-x11 \
    libxcb libx11 vulkan-headers vulkan-icd-loader zstd
  ```
  Ready-made `PKGBUILD`s and systemd units for each component are available in [`packaging/arch/`](./packaging/arch/README.md).
- **macOS (15+)**: `xcode-select --install`
- **Windows (10/11)**: Visual Studio 2022 Build Tools (Desktop development with C++), `stable-x86_64-pc-windows-msvc`, and `cmake` on `PATH`.

### Build Commands

```bash
# Full workspace (All-in-One desktop app, server, bridge, rooms, CLI)
cargo build --release --workspace

# Headless server + CLI only (no graphics dependencies)
cargo build --release -p resonance-server -p resonance-cli

# GUI-only remote client (no embedded server or SQLite; retains local DAC output)
cargo build --release -p resonance-gui --no-default-features

# Headless network DAC endpoint
cargo build --release -p resonance-bridge

# Peer-to-peer collaborative playlist rooms companion
cargo build --release -p resonance-rooms
```

---

## Documentation

- [Audio Output, Protocols & Zone Grouping](./docs/AUDIO_AND_PROTOCOLS.md) — Platform DAC setup (ALSA, CoreAudio, WASAPI), supported streaming protocols, and synchronized multi-zone groups.
- [Music Sources, Library & Playlists](./docs/SOURCES_AND_LIBRARY.md) — Local folders, SMB/NFS NAS shares, music-source plugins, lyrics/metadata enrichment, and mixed-source playlists.
- [Plugin System & SDK](./docs/PLUGINS.md) — Sandboxed `.rplugin` architecture, per-zone DSP chains, official plugins under [`plugins/`](./plugins/), and building custom plugins.
- [Network DAC Bridge](./docs/BRIDGE.md) — Lightweight headless DAC endpoint (`resonance-bridge`) for Raspberry Pis and dedicated audio hosts.
- [Collaborative Playlist Rooms](./docs/ROOMS.md) — Peer-to-peer shared playlists with `resonance-rooms` and optional self-hosted relays.
- [Architecture, Deployment Modes & Configuration](./docs/ARCHITECTURE.md) — Workspace architecture, deployment modes, companions (`resonance-bridge`, `resonance-rooms`), [`config.example.toml`](./config.example.toml), and `resonance-cli` reference.
- **API & Third-Party Clients**:
  - [Client Developer Guide](./docs/api/CLIENT_DEVELOPER_GUIDE.md)
  - [REST & Streaming API Reference](./docs/api/REST_API.md)
  - [WebSocket Events Reference](./docs/api/WEBSOCKET_EVENTS.md)
  - [RASP v1 Binary Wire Protocol](./docs/api/RASP_PROTOCOL.md)
  - OpenAPI 3.1 Specs: [Server YAML](./docs/api/openapi.yaml) / [JSON](./docs/api/openapi.json) · [Bridge YAML](./docs/api/bridge-openapi.yaml) / [JSON](./docs/api/bridge-openapi.json)

---

## Testing

```bash
cargo test --workspace --exclude resonance-gui
cargo test -p resonance-gui --bins
cargo check -p resonance-gui --no-default-features --tests
```

---

## AI / LLM Disclaimer

This project uses LLMs to substantially aid development, with human maintainers overseeing its design and verifying the implementation. We disclose this upfront so you can make an informed decision about whether it is for you. Special thanks to the authors of open-weight models and open-source inference engines that made it possible.

---

## Contributing

Using LLMs and coding agents is allowed when contributing, but pull requests must be opened by humans, not agents. Anyone opening a PR needs to understand every line of code they are proposing to merge and be ready to answer questions about it during review.

---

## Reporting Issues

Bug reports and feature suggestions are welcome, as long as they are opened, written, and verified by humans. AI-written bug reports will get you banned.

---

## License

Licensed under the [GNU Affero General Public License v3.0 or later (AGPL-3.0-or-later)](./LICENSE).
