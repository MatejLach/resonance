# Subsonic / OpenSubsonic (`org.resonance.source.subsonic`)

Official standalone Resonance plugin for streaming unmodified lossless music (`FLAC`, `ALAC`, `WAV`, `AIFF`, `DSD`, `WavPack`) from Subsonic and OpenSubsonic servers including **Navidrome**, **Gonic**, and **Airsonic**.

## Setup

1. Install and enable **Subsonic / OpenSubsonic** in **Settings → Plugins**.
2. Enter your **Server URL** (e.g. `http://192.168.1.50:4533` or `https://music.example.com`).
3. Choose an authentication mode:
   - **Username & Password (Salted MD5)** — standard Subsonic `u`/`t`/`s` authentication supported by Navidrome, Gonic, and Airsonic.
   - **OpenSubsonic API Key** — OpenSubsonic `apiKey` authentication for servers such as Navidrome.
4. Click **Verify Connection**, then **Sync** to import your tracks and playlists.

## Raw Stream Delivery

Every stream request uses `/rest/stream?id=<songId>&format=raw` without `maxBitRate` so upstream servers bypass player transcoding profiles and return the original file bytes. Resonance verifies HTTP response headers and file size before playback.

## Building & Packing from Source

```bash
cargo build --manifest-path plugins/subsonic/Cargo.toml --target wasm32-unknown-unknown --release
cp plugins/subsonic/target/wasm32-unknown-unknown/release/resonance_plugin_subsonic.wasm plugins/subsonic/plugin.wasm
resonance-cli plugin pack plugins/subsonic dist/subsonic.rplugin
```
