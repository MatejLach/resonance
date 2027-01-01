# Audio Output, Protocols & Zone Grouping

Resonance streams original lossless audio directly to local hardware DACs, lightweight `resonance-bridge` endpoints, and network streamers. If a track exceeds an output device's native sample rate or bit depth, Resonance reports the mismatch in the Signal Path instead of silently resampling or truncating.

---

## Supported Playback Protocols

| Protocol | Example Targets | Lossless Ceiling | Notes | Discovery / Manual URI |
|---|---|---|---|---|
| **Local Hardware DAC** | USB / PCIe / I2S DACs on Linux (ALSA), macOS (CoreAudio), Windows (WASAPI) | 32-bit / 768 kHz integer PCM | Exclusive hardware mode, fixed pass-through volume | Automatic |
| **Resonance Bridge (RASP)** | Linux / macOS / Windows hosts, Raspberry Pi DACs, and [Volumio 4 plugin](../packaging/volumio-resonance-bridge/README.md) | 32-bit / 768 kHz integer PCM | Exclusive hardware output, native RASP (`8766/udp` + `8768/tcp`), native gapless, acoustic VU telemetry, sub-millisecond multi-room sync | mDNS (`_resonance-bridge._tcp`) / `bridge://host:8766` |
| **SlimProto (Squeezelite)** | Eversolo, WiiM, Volumio, piCorePlayer, Moode, and others | 32-bit / 768 kHz FLAC/ALAC/WAV/AIFF + DSD | Native gapless, fixed pass-through by default | TCP/UDP port `3483` |
| **UPnP / DLNA & OpenHome** | Volumio, Eversolo, WiiM, Linn, Naim, Cambridge, and others | 24-bit / 192 kHz FLAC/ALAC/WAV/AIFF | Original byte pass-through or bit-exact WAV unpack, gapless | SSDP / `http://host:port/description.xml` |
| **MPD Direct** | Volumio, Moode, DietPi, and other MPD-based streamers | 32-bit / 768 kHz FLAC/ALAC/WAV/AIFF + DSD | Direct TCP control and native gapless queueing | mDNS (`_mpd._tcp`) / `mpd://host:6600` |
| **Google Cast** *(Plugin)* | Eversolo, WiiM, KEF, Chromecast Audio, and Cast speakers | 24-bit / 96 kHz FLAC / WAV | Lossless stream via CastV2 | mDNS (`_googlecast._tcp`) / plugin settings |
| **Sonos** *(Plugin)* | Sonos Era, Five, Amp, Port, Arc, One, and others | 24-bit / 48 kHz (S2) / 16-bit / 48 kHz (S1) | Lossless HTTP stream + native `x-rincon:` hardware grouping | SSDP / plugin settings |
| **AirPlay 1 (RAOP)** *(Plugin)* | Volumio (Shairport Sync), Eversolo, WiiM, HomePod, Apple TV, and others | 16-bit / 44.1 kHz ALAC | ALAC over RTP (never AAC); optional in-plugin hi-res downsample to 44.1 kHz CD floor | mDNS (`_raop._tcp`) / plugin settings |

---

## Platform Hardware Audio Setup

### Linux — ALSA Direct Hardware (`hw:X,Y`)

To let Resonance open your USB, PCIe, or I2S DAC directly without OS mixing:

1. Add your user to the `audio` group (`sudo usermod -aG audio $USER`).
2. Ensure PipeWire or PulseAudio is not holding the DAC open (for example, set the DAC's profile to **Off** in `pavucontrol` or via `wpctl`).
3. Verify device IDs with `aplay -l`. Card 1, Device 0 corresponds to `hw:1,0`, which Resonance lists automatically under **Settings → Devices & Zones**.

### macOS — CoreAudio Exclusive Hog Mode & Integer Mode

Resonance uses `CoreAudio.framework` directly:

- Acquires exclusive Hog Mode (`kAudioDevicePropertyHogMode`) during playback and releases it automatically on stop or exit.
- Selects native signed integer physical formats (`kAudioStreamPropertyPhysicalFormat`) directly on the hardware stream, bypassing macOS's floating-point mixer and sample-rate converter.
- Switches `kAudioDevicePropertyNominalSampleRate` per track automatically (no manual changes in *Audio MIDI Setup* needed). Close other apps holding exclusive mode on the same DAC before playing.

### Windows — WASAPI Exclusive Mode

Resonance uses event-driven **WASAPI Exclusive Mode** (`AUDCLNT_SHAREMODE_EXCLUSIVE | AUDCLNT_STREAMFLAGS_EVENTCALLBACK`) with MMCSS `"Pro Audio"` thread priority:

- Bypasses the Windows Audio Engine mixer, APOs, and software resampling.
- Negotiates `WAVEFORMATEXTENSIBLE` integer PCM (16-bit, 24-bit packed, 24-bit in 32-bit, or 32-bit).
- In **Sound Settings → More sound settings → [Your DAC] → Properties → Advanced**, make sure **Allow applications to take exclusive control of this device** is enabled (the Windows default).

---

## Headless Network DAC Endpoint (`resonance-bridge`)

Run `resonance-bridge` on any Linux, macOS, or Windows machine attached to a DAC to expose it as a network zone with live VU telemetry and scheduled multi-room starts:

```bash
# Automatic LAN discovery via mDNS (_resonance-bridge._tcp.local)
resonance-bridge --name "Living Room DAC" --port 8766

# Optional Bearer token authentication (prefer --token-file or RESONANCE_BRIDGE_TOKEN)
resonance-bridge --name "Studio DAC" --port 8766 --token-file /etc/resonance/bridge.token
```

Register manually across VLANs via `bridge://192.168.1.60:8766` (or `bridge://your-secret-token@192.168.1.60:8766`) in **Settings → Devices & Zones**, `config.toml`, or `resonance-cli add-device`.

See the [Network DAC Bridge Guide](./BRIDGE.md) for deployment scenarios, CLI flags, `systemd` services, Bearer token files, and firewall ports, and the [RASP v1 Binary Wire Protocol Specification](./api/RASP_PROTOCOL.md) for the binary protocol wire format.

---

## Synchronized Multi-Zone Grouping

Resonance only allows grouping zones that can play **hardware-synchronized audio** within the same sync protocol. Cross-protocol groups (for example mixing a RASP DAC with a Sonos speaker) and protocols without hardware clock locking are strictly disallowed so groups never silently drift out of phase.

### Supported Synchronized Group Families

| Sync Family | Eligible Zones | Synchronization Mechanism | Per-Member Manual Delay (`sync_offset_ms`) |
|---|---|---|---|
| **RASP** | Server-attached local DACs (in-process `RaspEndpointHandle`), remote client-local DACs (embedded bridge on ephemeral ports), standalone `resonance-bridge`, and the [Volumio 4 plugin](../packaging/volumio-resonance-bridge/README.md) | 48-byte binary UDP `RCLK` clock discipline (`8766/udp`), sample-indexed TCP PCM (`8768/tcp`), elected DAC Clock Master, and continuous endpoint PLL (`±300 ppm` Micro-ASRC) | Supported live (`-5000..=+5000 ms`) |
| **Sonos Native** | Two or more Sonos speakers discovered via the official **Sonos** plugin (`org.resonance.renderer.sonos`) | Native Sonos hardware bonding (`AVTransport:1` `x-rincon:` coordinator/follower bonding + `BecomeCoordinatorOfStandaloneGroup` on disband) | Managed natively in Sonos hardware |

### RASP Sub-Millisecond Sync (Local DACs, `resonance-bridge`, & Volumio 4 Plugin)

Whenever every zone in a group is a local hardware DAC (server-attached or client-local) or a `resonance-bridge` endpoint — including Volumio 4 devices running the [Volumio Resonance Bridge plugin](../packaging/volumio-resonance-bridge/README.md) — Resonance coordinates the group in a unified **RASP (Resonance Audio Synchronization Protocol)** clock domain:

- **Single Server-Side Decode & Deferred Hardware Readiness**: `resonance-server` decodes the track (and runs any group DSP) once and fans out sample-indexed integer PCM chunks in-process (for server-attached local DACs) or over TCP (`8768/tcp` for standalone bridges, or ephemeral ports for remote desktop client-local DACs). Every endpoint opens its DAC exclusively at the native sample rate, starts DMA clocking digital silence, and reports its live hardware delay before acknowledging readiness. If any member cannot natively lock the format or exclusivity, all members roll back atomically with `BitPerfectBlocked`.
- **Sample-Exact Scheduled Start & DAC Clock Master**: A 48-byte binary UDP clock discipline (`8766/udp`, `CLOCK_MONOTONIC_RAW`) aligns remote endpoint clocks via a min-RTT-gated 2-state Kalman filter. Every DAC splices `start_sample_index` (`0` on track start, or the exact seek/resume sample index) into its running DMA ring with exact leading silence frames (`N_pad`). The elected **Group Clock Master** streams untouched integer PCM clocked purely by its DAC crystal (`HardwareExclusive`, strictly bit-perfect); followers track the Master's 4 Hz `ClockAnchor` broadcasts locally using a critically damped PI controller driving smooth cubic-Hermite Micro-ASRC (±300 ppm max). Because followers run Micro-ASRC, the multi-room group's aggregate `SignalPath.verdict` honestly reports `NonBitPerfect` (`"RASP multi-room follower Micro-ASRC active (Group Clock Master remains bit-perfect)"`) while showing the Clock Master stage as bit-perfect.
- **Gapless Grouped Playback & Live Offset Calibration**: Matching-format consecutive tracks splice continuously without closing hardware DACs. Adjust per-zone acoustic delay (`sync_offset_ms`, `-5000..=+5000 ms`) live during playback under **Settings → Devices & Zones** to compensate for acoustic speaker distance or downstream DSP/AVR latency. All groups and offsets persist in SQLite.
- **Acoustic-Aligned Metering & Immediate DAC Release**: Live VU, spectrum, and waveform meters are delayed to match the Group Clock Master's acoustic DMA drain point, and stopping playback closes every hardware DAC handle immediately.

### Sonos Native Hardware Grouping (`x-rincon:`)

When grouping two or more **Sonos** speakers:

- Resonance checks the strict capability intersection across all grouped speakers before touching hardware (for example, grouping a Sonos S2 24-bit/48 kHz speaker with a Sonos S1 16-bit/48 kHz speaker caps the group at 16-bit/48 kHz and blocks 24-bit tracks atomically with `BitPerfectBlocked`).
- Resonance promotes the first speaker to standalone coordinator, bonds every follower natively in hardware via `AVTransport:1::SetAVTransportURI("x-rincon:<COORDINATOR_RINCON>")`, and streams lossless audio (or group DSP `/dsp.wav`) **once** to the coordinator. Sonos distributes and clock-locks all bonded speakers in hardware.
- Transport controls (`play`, `pause`, `resume`, `seek`, `stop`) drive the coordinator, volume/mute updates fan out across members with honest Signal Path tracking (reporting group-level `VerifiedBitPerfect` when lossless and all speakers are unattenuated/unmuted, and downgrading to `NonBitPerfect` if any member is attenuated or muted), and **Ungroup** calls `BecomeCoordinatorOfStandaloneGroup` on every follower to restore standalone playback.

### Solo-Only Protocols

**OpenHome**, **UPnP/DLNA**, **MPD Direct**, **SlimProto**, **AirPlay 1 (RAOP)**, and **Google Cast** do not expose hardware-locked multi-room sync across independent receivers and cannot be grouped together (neither with each other nor with RASP/Sonos zones):

- To add Raspberry Pi, Linux, macOS, Windows, or Volumio 4 players to a synchronized multi-room group, install `resonance-bridge` (or the [Volumio Resonance Bridge plugin](../packaging/volumio-resonance-bridge/README.md)) so all rooms run over RASP.
- For **Google Cast**, create a **Speaker Group** in the Google Home app — Resonance discovers Google Home Speaker Groups directly as a single Cast zone whose synchronization is handled natively by Cast firmware.

### Grouping via CLI

```bash
resonance-cli create-group --name "Living Room + Studio" --zone <zone-1> --zone <zone-2>
resonance-cli play-album <group-id> <album-id>
resonance-cli group-offset <group-id> <member-zone-id> 12   # RASP groups only
resonance-cli resync-group <group-id>
resonance-cli ungroup <group-id>
```
