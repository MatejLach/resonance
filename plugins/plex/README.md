# Plex Media Server (`org.resonance.source.plex`)

Official standalone Resonance plugin for streaming unmodified, bit-perfect lossless music (`FLAC`, `ALAC`, `WAV`, `AIFF`, `DSD`, `WavPack`) from your **Plex Media Server**.

## End-User Sign-In (Official Plex PIN OAuth — Zero API Keys)

1. Install and enable **Plex Media Server** in **Settings → Plugins**.
2. Click **Start Plex Sign-In** — Resonance displays a short code and link (`https://plex.tv/link`).
3. Approve the code in your browser while signed in to your Plex account.
4. Click **Complete Plex Sign-In** — Resonance automatically discovers your Plex Media Server (preferring your fast local LAN address, with automatic `*.plex.direct` TLS fallback) and saves the session token securely.
5. Click **Sync** to import your lossless music catalog into Resonance.

## Bit-Perfect Guarantee

Every track resolves its exact Plex media file part (`/library/parts/.../file.flac`) and streams directly with `?download=1` and `X-Plex-Token`, bypassing Plex's transcoder completely for bit-exact lossless playback.

## Building & Packing from Source

```bash
cargo build --manifest-path plugins/plex/Cargo.toml --target wasm32-unknown-unknown --release
cp plugins/plex/target/wasm32-unknown-unknown/release/resonance_plugin_plex.wasm plugins/plex/plugin.wasm
resonance-cli plugin pack plugins/plex dist/plex.rplugin
```
