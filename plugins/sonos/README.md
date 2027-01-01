# Sonos (`org.resonance.renderer.sonos`)

Official standalone **Resonance** output protocol plugin for **Sonos** speakers (Era 100/300, Five, Move 2, Roam, Port, Amp, Beam, Arc, One, Play:5, and legacy S1 devices).

## Bit-Perfect Guarantees
- Streams raw unmodified **FLAC**, **ALAC**, **WAV**, or **AIFF** directly over local HTTP (`AVTransport:1`) with full DIDL-Lite metadata and album artwork.
- Strictly enforces Sonos hardware ceilings (**Sonos S2**: up to 24-bit/48 kHz; **Sonos S1**: up to 16-bit/48 kHz) — tracks above 48 kHz are cleanly refused rather than resampled.
- Hardware volume & mute via `RenderingControl:1` and native Sonos hardware multi-room grouping (`AVTransport:1` `x-rincon:` bonding + `BecomeCoordinatorOfStandaloneGroup`, plus `ZoneGroupTopology:1` inspection).
- Group two or more Sonos speakers in **Settings → Devices & Zones → Zone Groups**: Resonance streams once to the coordinator and bonds followers in hardware for locked multi-room playback.

## Installing
1. Open **Settings → Plugins** and click **Install** next to **Sonos** under **Official Output Protocol Plugins**.
2. Click **Enable** and then **Discover Devices** (or wait for the next automatic LAN sweep).
3. If your speakers are on another subnet, enter their IPs in **Manual Sonos Speakers** (e.g. `192.168.1.50, 192.168.1.51`).
