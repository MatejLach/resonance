# Google Cast / Chromecast (`org.resonance.renderer.chromecast`)

Official standalone **Resonance** output protocol plugin implementing the **CastV2** TLS + Protobuf wire protocol for **Chromecast Audio**, **Google/Nest**, **Eversolo**, **WiiM**, **KEF Wireless**, **Naim**, **Cambridge Audio**, and **Bluesound** Cast receivers.

## Bit-Perfect Guarantees
- Streams raw unmodified **FLAC** (`audio/flac`) or **WAV** (`audio/wav`) over local HTTP directly to the Default Media Receiver (`CC1AD845`).
- Enforces the Cast receiver's native hi-res lossless ceiling (**24-bit / 96 kHz**) — tracks above 96 kHz are cleanly refused rather than resampled or transcoded.
- Full hardware volume, mute, pause/resume, seek, artwork, and track metadata support.

## Installing
1. Open **Settings → Plugins** and click **Install** next to **Google Cast / Chromecast** under **Official Output Protocol Plugins**.
2. Click **Enable** and then **Discover Devices**.
3. If your Cast receiver is on another subnet, enter its IP in **Manual Cast Receivers** (e.g. `192.168.1.60:8009`).
