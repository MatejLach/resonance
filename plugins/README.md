# Official Resonance Plugins

These standalone `.rplugin` packages extend Resonance with third-party music servers, proprietary output protocols, and optional audio processing.

Each plugin is built against the public WebAssembly Plugin ABI documented in [`docs/PLUGINS.md`](../docs/PLUGINS.md). None of them are bundled into core playback or enabled by default.

## Available Official Plugins

### Lossless Music Sources

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`subsonic/`](subsonic/) | `org.resonance.source.subsonic` | Raw unmodified lossless streaming (`format=raw`) from **Subsonic / OpenSubsonic** servers (Navidrome, Gonic, Airsonic) via salted MD5 or API key | **Bit-Perfect Safe** |
| [`jellyfin/`](jellyfin/) | `org.resonance.source.jellyfin` | Direct unmodified lossless streaming (`static=true`) from **Jellyfin** with Username/Password or passwordless **Quick Connect** sign-in | **Bit-Perfect Safe** |
| [`emby/`](emby/) | `org.resonance.source.emby` | Direct unmodified lossless streaming (`static=true`) from **Emby Server** with standard account login | **Bit-Perfect Safe** |
| [`plex/`](plex/) | `org.resonance.source.plex` | Direct unmodified file streaming (`/library/parts/...?download=1`) from **Plex Media Server** via official `plex.tv/link` PIN sign-in & automatic server discovery | **Bit-Perfect Safe** |

### Output Protocol Plugins (Proprietary Hardware)

Resonance Core implements **open protocols only** (Local Exclusive DACs, UPnP AV, OpenHome, SlimProto, MPD Direct, Resonance Bridge). Support for proprietary hardware receivers lives cleanly in these isolated standalone `.rplugin` packages:

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`sonos/`](sonos/) | `org.resonance.renderer.sonos` | Direct unmodified FLAC/ALAC/WAV/AIFF playback to **Sonos** speakers (S2 up to 24-bit/48 kHz, S1 up to 16-bit/48 kHz) with native `ZoneGroupTopology` | **Bit-Perfect Safe** |
| [`chromecast/`](chromecast/) | `org.resonance.renderer.chromecast` | **Google Cast (`CastV2`)** TLS + Protobuf direct lossless FLAC/WAV streaming up to 24-bit/96 kHz | **Bit-Perfect Safe** |
| [`airplay/`](airplay/) | `org.resonance.renderer.airplay` | **AirPlay 1 (`RAOP`)** RTSP + pure-Rust 16-bit/44.1 kHz Apple Lossless (ALAC) over RTP (bit-exact for CD; optional in-plugin hi-res downsample strictly to 44.1 kHz CD floor, never AAC or <44.1 kHz) | **Bit-Perfect Safe** *(marks Signal Path when downsampling)* |

### Metadata & Gallery Providers

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`wikipedia/`](wikipedia/) | `org.resonance.metadata.wikipedia` | Artist and album photo galleries and encyclopedia summaries from **Wikipedia** & **Wikimedia Commons** (isolated cache, re-encoded raster images, polite `Retry-After` rate-limit handling) | **Bit-Perfect Safe** |

### Discovery Providers

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`mastodon-discover/`](mastodon-discover/) | `org.resonance.discover.mastodon` | Surfaces `#NowPlaying` and `#MusicDiscovery` recommendations from any public or token-authenticated **Mastodon / Fediverse** instance on the Discover screen, matched automatically against your library | **Bit-Perfect Safe** |

### Scrobblers & Playback Observers

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`lastfm/`](lastfm/) | `org.resonance.observer.lastfm` | Scrobbles completed plays, sends Now Playing updates, and optionally syncs loved tracks to **Last.fm** (API 2.0 with offline KV retry queue) | **Bit-Perfect Safe** |

### Optional Audio Processing Plugins

| Directory | Plugin ID | Description | Bit-Perfect Impact |
| --- | --- | --- | --- |
| [`parametric-eq/`](parametric-eq/) | `org.resonance.dsp.parametric-eq` | 64-bit 10-band Parametric Equalizer with interactive GPU frequency-response curve, 6 filter shapes, Auto Headroom, and AutoEQ / REW import | Modifies audio signal |
| [`convolution/`](convolution/) | `org.resonance.dsp.convolution` | 64-bit host-FFT overlap-add FIR Convolution Engine for room & headphone `.wav` impulse responses | Modifies audio signal |
| [`upsampler/`](upsampler/) | `org.resonance.dsp.upsampler` | 64-bit linear-phase 2x Sample Rate Converter (`44.1 → 88.2 kHz`, `48 → 96 kHz`, etc.) | Modifies audio signal |
| [`headphone-crossfeed/`](headphone-crossfeed/) | `org.resonance.dsp.headphone-crossfeed` | Natural speaker-like stereo imaging for headphones via 64-bit Bauer BS2B crossfeed | Modifies audio signal |
| [`tone-eq/`](tone-eq/) | `org.resonance.dsp.tone-eq` | 64-bit Bass/Treble shelving tone control with headroom preamp | Modifies audio signal |
| [`software-volume/`](software-volume/) | `org.resonance.dsp.software-volume` | 64-bit logarithmic software volume control (0–100%), mute, and stereo L/R balance | Modifies audio signal |

## Rebuilding Rust WASM Plugins & Packaging `.rplugin` Archives

- **Rust WASM plugins** (`subsonic`, `jellyfin`, `emby`, `plex`, `sonos`, `chromecast`, `airplay`, `wikipedia`, `mastodon-discover`, `lastfm`) include pre-built `plugin.wasm` modules so normal builds do not require the `wasm32-unknown-unknown` target. To recompile them from source after editing their `src/lib.rs`:

  ```bash
  ./scripts/build-wasm-plugins.sh
  ```

- **Pack any individual plugin folder** directly into a shareable `.rplugin` archive with `resonance-cli`:

  ```bash
  cargo run -p resonance-cli -- plugin pack plugins/subsonic dist/subsonic.rplugin
  cargo run -p resonance-cli -- plugin pack plugins/sonos dist/sonos.rplugin
  cargo run -p resonance-cli -- plugin pack plugins/wikipedia dist/wikipedia.rplugin
  cargo run -p resonance-cli -- plugin pack plugins/mastodon-discover dist/mastodon-discover.rplugin
  cargo run -p resonance-cli -- plugin pack plugins/lastfm dist/lastfm.rplugin
  cargo run -p resonance-cli -- plugin pack plugins/parametric-eq dist/parametric-eq.rplugin
  ```

- **Or pack all 16 official plugins at once** into `dist/plugins/`:

  ```bash
  ./scripts/pack-plugins.sh
  ```

## Installing a `.rplugin`

- **Desktop GUI**: Open **Settings → Plugins**, click **Install** next to any official music source, output protocol, metadata provider, discovery provider, playback observer, or DSP plugin, or install any `.rplugin` file from disk.
- **CLI**:
  ```bash
  resonance-cli plugin install dist/wikipedia.rplugin --enable
  # or install directly from the built-in official catalog:
  resonance-cli plugin install-reference org.resonance.source.subsonic
  resonance-cli plugin install-reference org.resonance.source.jellyfin
  resonance-cli plugin install-reference org.resonance.source.emby
  resonance-cli plugin install-reference org.resonance.source.plex
  resonance-cli plugin install-reference org.resonance.renderer.sonos
  resonance-cli plugin install-reference org.resonance.renderer.chromecast
  resonance-cli plugin install-reference org.resonance.renderer.airplay
  resonance-cli plugin install-reference org.resonance.metadata.wikipedia
  resonance-cli plugin install-reference org.resonance.discover.mastodon
  resonance-cli plugin install-reference org.resonance.observer.lastfm
  resonance-cli plugin install-reference org.resonance.dsp.parametric-eq
  ```

To build your own third-party plugin, copy any folder in `plugins/` as a starting template or follow the full Rust/WASM SDK guide in [`docs/PLUGINS.md`](../docs/PLUGINS.md).
