# AirPlay (`org.resonance.renderer.airplay`)

Official standalone **Resonance** output protocol plugin implementing **AirPlay 1 (RAOP)** RTSP 1.0 signaling, pure-Rust **Apple Lossless (ALAC)** verbatim RTP packetization, and an optional in-sandbox CD-quality hi-res downsampler.

## Audio Quality & CD-Quality Floor
- **NEVER** negotiates lossy AAC — strictly announces and streams `AppleLossless` (`ALAC`) verbatim **16-bit / 44.1 kHz** stereo frames.
- **Native 16-bit / 44.1 kHz (CD quality)**: Always streamed **bit-for-bit identical** to the decoded source (zero resampling, zero dithering; Signal Path reports **Verified Bit-Perfect**).
- **Hi-Res (`> 44.1 kHz` or `> 16-bit`)**: When **Downsample Hi-Res to CD Quality** is enabled (default), tracks up to 768 kHz / 32-bit are cleanly converted inside the WebAssembly plugin down to lossless **16-bit / 44.1 kHz ALAC** using a linear-phase 16-lobe Blackman-Harris windowed-sinc anti-aliasing filter and decorrelated stereo TPDF dithering (Signal Path reports **Enhanced by Plugins**). Disable that option in settings to strictly block hi-res tracks instead.
- **Strict 44.1 kHz Floor**: Output is permanently locked to 44.1 kHz CD quality and never goes lower; tracks below 44.1 kHz are always refused rather than upsampled.
- Full hardware/receiver volume & mute via RTSP `SET_PARAMETER` (`volume: -30.0..0.0 dB`, `-144.0 dB` mute), plus pause/resume (`FLUSH`/`RECORD`), seek, and clean `TEARDOWN`.

## Installing
1. Open **Settings → Plugins** and click **Install** next to **AirPlay** under **Official Output Protocol Plugins**.
2. Click **Enable** and then **Discover Devices**.
3. If your receiver is on another subnet, enter its IP in **Manual AirPlay Receivers** (e.g. `192.168.1.70:5000`).
