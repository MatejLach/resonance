# Emby Media Server (`org.resonance.source.emby`)

Official standalone Resonance plugin for streaming unmodified, bit-perfect lossless music (`FLAC`, `ALAC`, `WAV`, `AIFF`, `DSD`, `WavPack`) from your **Emby** server.

## End-User Sign-In (Zero API Keys)

1. Install and enable **Emby Media Server** in **Settings → Plugins**.
2. Set your **Emby Server URL** (e.g. `http://192.168.1.50:8096` or `https://emby.example.com`).
3. Enter your **Username** and **Password**, then click **Sign In to Emby** (or **Test** / **Sync** directly).
4. Click **Sync** to import your lossless music catalog into Resonance.

## Bit-Perfect Guarantee

All tracks stream directly from Emby's `/emby/Audio/{id}/stream?static=true` endpoint so Emby serves the raw, unmodified original file bytes without transcoding or resampling.

## Building & Packing from Source

```bash
cargo build --manifest-path plugins/emby/Cargo.toml --target wasm32-unknown-unknown --release
cp plugins/emby/target/wasm32-unknown-unknown/release/resonance_plugin_emby.wasm plugins/emby/plugin.wasm
resonance-cli plugin pack plugins/emby dist/emby.rplugin
```
