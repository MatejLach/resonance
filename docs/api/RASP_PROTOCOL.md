# RASP v1 Binary Wire Protocol Specification

**RASP (Resonance Audio Synchronization Protocol)** is the binary UDP clock-discipline and TCP sample-indexed PCM streaming protocol used between Resonance Core (`resonance-server`) and hardware DAC endpoints (`resonance-bridge`, the embedded desktop client bridge, the Volumio 4 plugin, or third-party native bridge implementations).

RASP pairs with the 4-route Bridge HTTP API v1 ([`bridge-openapi.yaml`](./bridge-openapi.yaml) / [`bridge-openapi.json`](./bridge-openapi.json)) used for discovery, hardware capability inspection, live read-only status, and DAC release. For end-user installation, CLI flags, `systemd` services, and firewall configuration, see the [Network DAC Bridge Guide](../BRIDGE.md).

Canonical reference implementation: [`crates/resonance-protocol/src/rasp.rs`](../../crates/resonance-protocol/src/rasp.rs), [`crates/resonance-bridge/src/rasp_server.rs`](../../crates/resonance-bridge/src/rasp_server.rs), and [`crates/resonance-renderers/src/rasp_client.rs`](../../crates/resonance-renderers/src/rasp_client.rs).

All multi-byte integer and IEEE-754 floating-point binary fields are encoded in **big-endian (network byte order)**. Raw PCM sample payloads inside `AudioChunk` are **little-endian integer PCM** matching the negotiated `wire_pcm_format`.

---

## 1. Time Base & Socket QoS

- **Raw monotonic clock**: Timestamps (`t1`, `t2`, `t3`, `endpoint_raw_ns`, `start_endpoint_ns`, `anchor_endpoint_ns`) are unsigned 64-bit nanoseconds from a process-local raw hardware monotonic counter (`CLOCK_MONOTONIC_RAW` on Linux, `mach_absolute_time` on macOS, `QueryPerformanceCounter` on Windows) initialized with a `+1,000,000,000 ns` (`+1 s`) origin offset so small delay subtractions cannot underflow.
- **Socket options**: Both TCP and UDP sockets apply best-effort DiffServ Expedited Forwarding QoS marking (`DSCP EF = 46`, IPv4 `TOS = 0xB8`), and TCP connections set `TCP_NODELAY = true`.

---

## 2. Binary UDP Clock Sync (`RCLK`, Default Port `8766/udp`)

Fixed **48-byte** big-endian datagram exchanged between Resonance Core (`t1`, `t4`) and the endpoint (`t2`, `t3`) to feed the server's min-RTT-gated 2-state Kalman filter (`[offset_ns, skew_ppm]`, clamped to `±250 ppm`, locked after `>= 3` accepted samples):

| Byte Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0..4` | 4 | `[u8; 4]` | `magic` | ASCII `"RCLK"` (`0x52 0x43 0x4C 0x4B`) |
| `4` | 1 | `u8` | `version` | Protocol version (`1`) |
| `5` | 1 | `u8` | `kind` | `1` = `Request` (server → endpoint), `2` = `Response` (endpoint → server) |
| `6..8` | 2 | `[u8; 2]` | `reserved` | Zero bytes (`0x00 0x00`) |
| `8..12` | 4 | `u32 BE` | `seq` | Monotonic request sequence number echoed in `Response` |
| `12..16` | 4 | `u32 BE` | `flags` | Reserved flags (`0`) |
| `16..24` | 8 | `u64 BE` | `t1_client_tx_ns` | Server raw monotonic TX timestamp (echoed in `Response`) |
| `24..32` | 8 | `u64 BE` | `t2_endpoint_rx_ns` | Endpoint raw monotonic RX timestamp (`0` in `Request`) |
| `32..40` | 8 | `u64 BE` | `t3_endpoint_tx_ns` | Endpoint raw monotonic TX timestamp (`0` in `Request`) |
| `40..48` | 8 | `[u8; 8]` | `auth_tag` | First 8 bytes of `blake3::keyed_hash(blake3::hash(token.trim()), bytes[0..40])`, or 8 zero bytes when authentication is disabled |

Malformed packets or packets failing constant-time MAC verification are silently dropped by the UDP server.

---

## 3. Binary TCP Audio & Control Stream (Default Port `8768/tcp`)

Every message on the persistent TCP connection uses an **8-byte big-endian frame header** followed by `payload_len` bytes (hard ceiling `RASP_MAX_FRAME_PAYLOAD = 4 MiB` / `4,194,304` bytes):

| Byte Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0` | 1 | `u8` | `kind` | Frame opcode (`0x01`–`0x09`) |
| `1..4` | 3 | `[u8; 3]` | `reserved` | Zero bytes (`0x00 0x00 0x00`) |
| `4..8` | 4 | `u32 BE` | `payload_len` | Payload length in bytes (`<= 4,194,304`) |
| `8..(8 + payload_len)` | var | `[u8]` | `payload` | UTF-8 JSON object or fixed big-endian binary payload |

### TCP Frame Opcodes

| Opcode | Name | Direction | Encoding | Purpose |
|---|---|---|---|---|
| `0x01` | `AuthHello` | Server → Endpoint | JSON | Session handshake: `{ protocol_version: 1, device_id, session_id, auth_digest: [u8; 32] }`. `auth_digest` is the 32-byte `blake3::hash(token.trim())` digest (or 32 zero bytes when unauthenticated). |
| `0x02` | `AuthAck` | Endpoint → Server | JSON | Handshake reply: `{ ok, error, endpoint_raw_ns }`. On `!ok` (version mismatch, invalid digest, unknown `device_id`), the endpoint closes the TCP connection after sending `AuthAck`. |
| `0x03` | `StreamSetup` | Server → Endpoint | JSON | Open/reconfigure DAC for a stream: `{ stream_id, sample_rate, bit_depth, channels, wire_pcm_format, role, drift_mode, require_exclusive, forbid_software_volume, source_codec, track_title, duration_ms, static_offset_ns, upstream_stages }`. |
| `0x04` | `StreamReady` | Endpoint → Server | JSON | Deferred hardware-ready ACK sent **after** opening the DAC, locking its sample rate, starting DMA silence pre-roll, and reading live hardware delay: `{ stream_id, ok, bit_perfect_blocked, error, negotiated_format, exclusive, unity_volume, hw_delay_ns, endpoint_raw_ns, signal_path }`. |
| `0x05` | `AudioChunk` | Server → Endpoint | Binary | 20-byte BE header + raw interleaved little-endian integer PCM frames. |
| `0x06` | `StartAt` | Server → Endpoint | Binary (28 B) | Sample-exact splice schedule (`start_sample_index` at `start_endpoint_ns` + `static_offset_ns`). |
| `0x07` | `ClockAnchor` | Server → Endpoint | Binary (36 B) | Periodic Clock Master anchor broadcast (`~4 Hz`) consumed by `GroupFollower` endpoints to lock their local Micro-ASRC PLL. |
| `0x08` | `Telemetry` | Endpoint → Server | Binary (194 B) | Live DAC position, hardware delay, buffer fill, drift/PPM, transport status, flags, and acoustic-aligned VU/spectrum/waveform meters. |
| `0x09` | `Control` | Server → Endpoint | JSON | Tagged control command (`{"op": "..."}`): `"pause"`, `"resume_at"`, `"flush"`, `"update_offset"`, `"track_transition"`, `"stop_and_release"`. |

### Enum & Wire Value Tables

- **`RaspRole`** (JSON PascalCase / wire `u8`): `SoloMaster` (`0`), `GroupMaster` (`1`), `GroupFollower` (`2`).
- **`RaspDriftMode`** (JSON PascalCase / wire `u8`): `None` (`0`, mandatory for solo and Clock Master), `MicroAsrc` (`1`, cubic-Hermite fractional resampling, `±300 ppm` clamp), `SparseZeroCrossSlip` (`2`, integer zero-crossing slip).
- **`BitPerfectPcmFormat`** (JSON PascalCase / wire `u8`): `S16Le` (`1`), `S24_3Le` (`2`), `S24In32LowLe` (`3`), `S24In32HighLe` (`4`), `S32Le` (`5`).
- **`PlaybackStatus` in `Telemetry`** (wire `u8`): `0` = `Stopped`, `1` = `Playing`, `2` = `Paused`, `3` = `Buffering`, `4` = `Error`.

### Binary Frame Payload Layouts

**`0x05 AudioChunk`** (20-byte header + raw PCM bytes):

| Payload Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0..4` | 4 | `u32 BE` | `stream_id` | Active stream identifier |
| `4..12` | 8 | `u64 BE` | `sample_index` | Index of the first PCM frame in this chunk (continuous across gapless tracks) |
| `12..16` | 4 | `u32 BE` | `frame_count` | Number of multi-channel PCM frames in `pcm_bytes` |
| `16..20` | 4 | `u32 BE` | `flags` | Bit `0` (`0x01`) = `CHUNK_FLAG_TRACK_BOUNDARY`; Bit `1` (`0x02`) = `CHUNK_FLAG_END_OF_STREAM` |
| `20..` | var | `[u8]` | `pcm_bytes` | Interleaved little-endian integer PCM matching `wire_pcm_format` |

**`0x06 StartAt`** (28 bytes):

| Payload Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0..4` | 4 | `u32 BE` | `stream_id` | Active stream identifier |
| `4..12` | 8 | `u64 BE` | `start_sample_index` | Sample index to splice into DMA output |
| `12..20` | 8 | `u64 BE` | `start_endpoint_ns` | Target endpoint raw monotonic timestamp (`ns`) at which `start_sample_index` reaches the acoustic output (DAC compensates for live `hw_delay_ns`) |
| `20..28` | 8 | `i64 BE` | `static_offset_ns` | Per-member acoustic calibration offset (`-5,000,000,000..=+5,000,000,000 ns`) |

**`0x07 ClockAnchor`** (36 bytes):

| Payload Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0..4` | 4 | `u32 BE` | `stream_id` | Active stream identifier |
| `4..12` | 8 | `u64 BE` | `anchor_endpoint_ns` | Anchor timestamp translated into the receiving follower's raw monotonic clock (`ns`) |
| `12..20` | 8 | `u64 BE` | `anchor_sample_index` | Sample index acoustically playing at the Clock Master at `anchor_endpoint_ns` |
| `20..28` | 8 | `f64 BE` | `master_skew_ppm` | Clock Master's observed frequency skew relative to server clock (`ppm`) |
| `28..36` | 8 | `i64 BE` | `static_offset_ns` | Per-member acoustic calibration offset (`ns`) |

**`0x08 Telemetry`** (194 bytes):

| Payload Offset | Size | Type | Field | Description |
|---|---|---|---|---|
| `0..4` | 4 | `u32 BE` | `stream_id` | Active stream identifier |
| `4..12` | 8 | `u64 BE` | `endpoint_raw_ns` | Endpoint raw monotonic timestamp when telemetry was sampled (`ns`) |
| `12..20` | 8 | `u64 BE` | `played_sample_index` | Acoustic sample index (`written_sample_index - hw_delay_frames`) |
| `20..28` | 8 | `u64 BE` | `written_sample_index` | Total sample frames written to the OS DAC DMA ring |
| `28..36` | 8 | `u64 BE` | `hw_delay_ns` | Live hardware/DMA buffer latency (`ns`) |
| `36..40` | 4 | `u32 BE` | `buffered_frames` | Unplayed frames currently queued in the endpoint's jitter buffer |
| `40..44` | 4 | `f32 BE` | `drift_ms` | Current smoothed follower drift error (`ms`; `0.0` on Master/Solo) |
| `44..48` | 4 | `f32 BE` | `active_ppm` | Current follower Micro-ASRC pull rate (`ppm`; `0.0` on Master/Solo) |
| `48` | 1 | `u8` | `status` | Wire `PlaybackStatus` (`0`..`4`) |
| `49` | 1 | `u8` | `flags` | Bit `0` (`0x01`) = `TRACK_FINISHED`; Bit `1` (`0x02`) = `DAC_CLOCKING`; Bit `2` (`0x04`) = `GAPLESS_ADVANCED` |
| `50..74` | 24 | `6 × f32 BE` | `vu_db` | `left_rms_db`, `right_rms_db`, `left_peak_db`, `right_peak_db`, `left_peak_hold_db`, `right_peak_hold_db` |
| `74..98` | 24 | `[u8; 24]` | `spectrum_bands` | 24 FFT bands quantized linearly (`0..=255` → `0.0..=1.0`) |
| `98..146` | 48 | `[i8; 48]` | `waveform_left` | 48 left-channel waveform samples quantized linearly (`-127..=127` → `-1.0..=1.0`) |
| `146..194` | 48 | `[i8; 48]` | `waveform_right` | 48 right-channel waveform samples quantized linearly (`-127..=127` → `-1.0..=1.0`) |

### `0x09 Control` Command Payloads (JSON, Tagged by `"op"`)

- `{"op": "pause", "stream_id": 1}` — Fade to silence and hold playback without releasing the DAC clock.
- `{"op": "resume_at", "stream_id": 1, "sample_index": 44100, "start_endpoint_ns": ..., "static_offset_ns": 0}` — Resume with a click-free 4 ms linear fade-in at `start_endpoint_ns`.
- `{"op": "flush", "stream_id": 1, "new_sample_index": 0}` — Discard buffered audio frames ahead of a seek or stream discontinuity.
- `{"op": "update_offset", "stream_id": 1, "static_offset_ns": 25000000}` — Apply a live per-member acoustic calibration offset without restarting playback.
- `{"op": "track_transition", "stream_id": 1, "sample_index": ..., "track_title": "...", "duration_ms": ...}` — Register metadata for an upcoming gapless track boundary at `sample_index`.
- `{"op": "stop_and_release", "stream_id": 1}` — Stop playback immediately and release the exclusive ALSA / CoreAudio / WASAPI hardware handle.

---

## 4. Session Lifecycle & Disconnect Semantics

1. Server opens TCP connection → sends `AuthHello` (`0x01`) → awaits `AuthAck` (`0x02`).
2. Server sends `StreamSetup` (`0x03`) → endpoint opens hardware DAC, starts silence pre-roll, and replies `StreamReady` (`0x04`). If `ok == false` with `bit_perfect_blocked == true`, Resonance surfaces `BitPerfectBlocked` (`422 Unprocessable Entity`).
3. Server pushes `AudioChunk` (`0x05`) frames to prime the endpoint jitter buffer, then sends `StartAt` (`0x06`) once every member is ready.
4. During playback, the endpoint streams `Telemetry` (`0x08`) continuously; in multi-room groups, the server relays `ClockAnchor` (`0x07`) at ~4 Hz from the Clock Master to every `GroupFollower`.
5. On `Control::StopAndRelease`, clean TCP EOF, or transport error, the endpoint stops the stream and immediately releases the exclusive OS hardware DAC handle so other applications (or Volumio native sources) can reclaim it without delay.
