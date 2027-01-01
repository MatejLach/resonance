# Jellyfin Media Server (`org.resonance.source.jellyfin`)

Official standalone Resonance plugin for streaming unmodified, bit-perfect lossless music (`FLAC`, `ALAC`, `WAV`, `AIFF`, `DSD`, `WavPack`) from your **Jellyfin** server.

## End-User Sign-In (Zero API Keys)

1. Install and enable **Jellyfin Media Server** in **Settings → Plugins**.
2. Set your **Jellyfin Server URL** (e.g. `http://192.168.1.50:8096` or `https://music.example.com`).
3. Sign in using either:
   - **Username & Password** — fill in your Jellyfin credentials and click **Sign In with Password** (or click **Test** / **Sync** directly).
   - **Quick Connect** — click **Start Quick Connect**, approve the 6-digit code in your Jellyfin web/mobile app, and click **Complete Quick Connect**.
4. Click **Sync** to import your lossless tracks into Resonance.

## Bit-Perfect Guarantee

All audio streams use Jellyfin's `/Audio/{id}/stream?static=true` endpoint so Jellyfin streams the exact unmodified lossless file bytes without transcoding or resampling.

## Building & Packing from Source

```bash
cargo build --manifest-path plugins/jellyfin/Cargo.toml --target wasm32-unknown-unknown --release
cp plugins/jellyfin/target/wasm32-unknown-unknown/release/resonance_plugin_jellyfin.wasm plugins/jellyfin/plugin.wasm
resonance-cli plugin pack plugins/jellyfin dist/jellyfin.rplugin
```
