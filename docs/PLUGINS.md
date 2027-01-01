# Resonance Plugin Development Guide (ABI v1)

Resonance keeps playback lossless and bit-perfect by default. Features that modify audio samples—such as software volume, headphone crossfeed, parametric EQ, sample rate conversion, or FIR room correction—are implemented as optional plugins rather than built into the core player.

Plugins can provide six capabilities:
- **Audio DSP** (`audio_dsp`): software volume, crossfeed, parametric EQ, upsampling/SRC, FIR convolution, and room correction, configured independently per zone.
- **Music Sources** (`music_source`): external music servers and streaming catalogs (Subsonic/OpenSubsonic, Plex, Jellyfin, Emby, Qobuz, TIDAL, etc.).
- **Renderer Protocols** (`renderer_protocol`): custom network streamers, speakers, or hardware endpoints (Sonos, Google Cast, AirPlay, etc.).
- **Metadata Providers** (`metadata_provider`): additional lyrics providers on the Lyrics view, plus editorial biographies, album sections, and photo galleries (e.g. Wikipedia / Wikimedia Commons) on the About view.
- **Discover Providers** (`discover_provider`): external recommendation shelves (e.g. Mastodon `#NowPlaying`, ListenBrainz, Bandcamp feeds) shown on the Discover view and matched automatically against your library.
- **Playback Observers** (`playback_observer`): passive async scrobblers and listening telemetry sinks (e.g. Last.fm, Libre.fm, Maloja) running outside the audio path.

Each plugin is distributed as a single `.rplugin` archive that runs on Linux, macOS, and Windows and can be managed from **Settings → Plugins**, `resonance-cli plugin`, or the REST API.

---

## 1. Security & Isolation Model

Plugins run inside a WebAssembly sandbox so a buggy or untrusted plugin cannot crash Resonance or access the host system:

| Isolation Layer | Enforcement Mechanism |
| --- | --- |
| **Memory & Crash Isolation** | Plugins execute inside a pure-Rust WebAssembly sandbox (`wasmi`) with bounded linear memory (default `32 MiB`, hard ceiling `64 MiB`). Out-of-bounds memory access, panics (`unreachable`), stack overflow, and divide-by-zero trap inside the sandbox instead of crashing Resonance. |
| **Infinite-Loop Protection** | Every guest call runs with instruction fuel metering (`max_dsp_fuel_per_packet` / `max_rpc_fuel_per_call`). Native host DSP intrinsics (`dsp_fft_f64`, `dsp_convolve_f64`) charge fuel proportional to `N log₂(N)` so heavy FFT or convolution work cannot starve playback. |
| **Fault Circuit Breaker** | If a DSP stage traps during playback (whether global or per-zone), Resonance auto-disables that stage, records the fault, emits a `plugin_faulted` WebSocket event, and keeps audio playing. |
| **Zero Ambient Authority** | Plugins have no filesystem access, no environment variables, and no raw OS sockets. Only explicit capability-gated imports under the `"resonance"` module are provided. Binary filter files (e.g. `.wav` impulse responses) are uploaded by the user via the API or GUI and exposed read-only through `resonance.blob_len` / `resonance.blob_read`. |
| **SSRF & Network Firewall** | Pure `audio_dsp` plugins are offline (requesting `allowed_hosts` or `allow_lan` is rejected at install time). `music_source`, `renderer_protocol`, `metadata_provider`, `discover_provider`, and `playback_observer` plugins may only contact hostnames listed in `manifest.toml` `permissions.allowed_hosts` (plus any public hostname configured via `server_url`, `instance_url`, `base_url`, or `url` settings, or private LAN IPs when `allow_lan = true`). DNS resolution passes through `ValidatingDnsResolver` (guarding against DNS rebinding), cloud metadata endpoints (`169.254.169.254`, `100.100.100.200`, `fd00:ec2::254`, `metadata.google.internal`, `metadata.goog`, `metadata`) are blocked, and HTTP 3xx redirects are disabled (`redirect::Policy::none()`). |
| **Isolated Storage & Secret Redaction** | Each plugin's key-value store (`plugin_kv`, capped at `64 KiB/value` and `1 MiB/plugin`) and binary blob store (`plugin_blobs`, capped at `16 MiB/blob`) are scoped by `plugin_id` or per-zone `instance_id`. Settings with `kind = "secret"` are never returned in plaintext over REST or WebSocket APIs. |
| **Speaker Protection & Clipping Telemetry** | After 64-bit float DSP processing, the host replaces `NaN`/`±Inf` with `0.0`, clamps output to `[-1.0, +1.0]`, counts clipped samples, and tracks peak dBFS and processing speed (`Nx`) before quantizing to integer DAC output. |
| **Bit-Perfect Integrity** | Resonance always forces `affects_bit_perfect = true` for any plugin declaring `audio_dsp`, regardless of what `manifest.toml` claims. Active DSP stages are always shown in the Signal Path. You can restore bit-perfect playback on one zone (**Bit-Perfect (This Zone)**) or globally (`POST /api/v1/playback/bit-perfect-mode`) while keeping music-source and renderer plugins active. |

---

## 2. Per-Zone Audio Processing Chains & Telemetry

Each playback zone can maintain its own ordered DSP filter chain:

- **Independent Per-Zone Chains**: Living room speakers can run FIR room correction, a headphone DAC can run crossfeed and parametric EQ, and a reference DAC can remain bit-perfect at the same time.
- **Multiple Instances & Ordering**: Add multiple instances of the same `audio_dsp` plugin to a zone, reorder them (`POST /api/v1/zones/{id}/dsp/reorder`), and A/B bypass stages without losing their settings or uploaded `.wav` impulse files.
- **Precedence Rules**:
  1. **Global Strict Bit-Perfect Mode** (`strict_bit_perfect_mode = true`) disables all signal-modifying plugins across every zone.
  2. **Per-Zone Bit-Perfect Mode** (`bit_perfect_mode = true`) keeps a specific zone bit-perfect even when other zones use DSP.
  3. **Per-Zone Custom Chain**: If a zone has configured `zone_dsp_instances`, it runs only its own enabled stages.
  4. **Global Fallback**: Otherwise, a zone inherits globally enabled `audio_dsp` plugins in priority order.
- **Live Telemetry (`DspTelemetry`)**: Whenever DSP is active on a zone, Resonance tracks and reports:
  - `processing_speed_x` — exponential moving average of real-time headroom (e.g. `42.5x` means the chain runs 42.5× faster than real-time; values `< 1.0x` indicate CPU underrun risk).
  - `clipped_samples` — cumulative count of samples that exceeded `[-1.0, +1.0]` and were clamped by the speaker protection guard (triggers a red warning in the Signal Path recommending lowering headroom preamp).
  - `peak_dbfs` — peak output level in dBFS (`0.0` = full scale, `-144.0` = digital silence).

---

## 3. Single-File `.rplugin` Package Format

A `.rplugin` file is a standard ZIP archive (max `16 MiB` compressed, `32 MiB` uncompressed, `64` entries, `manifest.toml` max `256 KiB`, `plugin.wasm` max `16 MiB`, zero path-traversal segments):

```text
my-plugin.rplugin (ZIP archive)
├── manifest.toml      # Required: plugin metadata, capabilities, permissions, settings schema
├── plugin.wasm        # Required: WebAssembly module (wasm32-unknown-unknown)
├── README.md          # Optional documentation
├── LICENSE            # Optional license text
└── icon.png           # Optional icon
```

You can package any plugin directory into a single `.rplugin` archive with `resonance-cli`:

```bash
resonance-cli plugin pack ./my-plugin-dir ./my-plugin.rplugin
```

And install it on a local or remote Resonance server:

```bash
resonance-cli --server http://192.168.1.10:8765 plugin install ./my-plugin.rplugin
```

---

## 4. Complete `manifest.toml` Reference

```toml
id = "com.example.qobuz-lossless"          # Required: 3-96 lowercase ASCII [a-z0-9._-]
name = "Qobuz Lossless"                    # Required: display name
version = "1.0.0"                          # Required: version string
api_version = 1                            # Required: must equal 1 (ABI v1.0)
author = "Your Name"                       # Required
description = "Stream lossless Hi-Res FLAC from Qobuz."
license = "MIT"                            # Optional
homepage = "https://example.com/plugin"    # Optional
runtime = "wasm"                           # Optional (default: "wasm")
entry = "plugin.wasm"                      # Optional (default: "plugin.wasm")
capabilities = ["music_source"]            # Any of: "audio_dsp", "music_source", "renderer_protocol", "metadata_provider", "discover_provider", "playback_observer"
affects_bit_perfect = false                # Always forced true by host if "audio_dsp" is present

[permissions]
allowed_hosts = ["www.qobuz.com", "*.qobuz.com"]  # Must be empty for pure audio_dsp plugins
allow_lan = false                                  # Set true for LAN renderers or self-hosted LAN music sources (disallowed on pure audio_dsp plugins)
kv_storage = true                                  # Isolated per-plugin KV store (max 1 MiB)

[limits]
max_memory_mb = 32                         # Clamped to host ceiling (4..=64 MiB)
max_fuel_per_call = 50000000               # Clamped to host fuel ceiling

# Declarative settings rendered automatically in Resonance GUI (Settings → Plugins)
[[settings]]
key = "api_token"
label = "User Auth Token"
description = "Stored securely and never returned in plaintext."
kind = "secret"                            # number | boolean | string | select | secret | file

[[settings]]
key = "max_quality"
label = "Preferred Lossless Tier"
kind = "select"
default = "hires_192"
options = [
  { value = "cd_16_44", label = "CD Lossless (16-bit / 44.1 kHz)" },
  { value = "hires_96", label = "Hi-Res (24-bit / 96 kHz)" },
  { value = "hires_192", label = "Studio Master (24-bit / 192 kHz)" },
]
```

Supported setting `kind` values:
- `number` (supports `default`, `min`, `max`, `step`, `unit`, and `scale = "linear" | "logarithmic"`)
- `boolean` (`default = true | false`)
- `string` (`default = "..."`)
- `select` (`default`, `options = [{ value, label }, ...]`)
- `secret` (redacted in all API responses; configured key names appear in `configured_secrets`)
- `file` — binary asset upload (e.g. `.wav` FIR impulse response, calibration table, or crossover preset, max `16 MiB`) uploaded via `POST /api/v1/plugins/{id}/blobs/{key}` or `POST /api/v1/zones/{id}/dsp/instances/{instance_id}/blobs/{key}` and read inside the sandbox via `resonance.blob_len` / `resonance.blob_read`.

---

## 5. Resonance Plugin ABI v1 Specification

Any language that compiles to standard WebAssembly (`wasm32-unknown-unknown`) — Rust, C, C++, Zig, TinyGo, AssemblyScript, or WAT — can implement Resonance plugins against **ABI v1 (`1.0`)**. All capability-specific exports and host imports are optional unless required by the declared capability.

### 5.1 Required Exports (All Plugins)

| Export | Signature | Description |
| --- | --- | --- |
| `memory` | Linear memory | Standard exported WebAssembly linear memory. |
| `res_api_version` | `() -> i32` | Must return `1`. |
| `res_alloc` | `(len: i32) -> i32` | Allocate `len` bytes in linear memory (8-byte aligned for `f64` DSP buffers). |
| `res_dealloc` | `(ptr: i32, len: i32)` | Optional: free a previously allocated host buffer. |

### 5.2 Capability-Gated Host Imports (`"resonance"` Module)

| Import | Signature | Permission / Scope | Return Value |
| --- | --- | --- | --- |
| `resonance.log` | `(level: i32, ptr: i32, len: i32)` | None (rate-limited to 32/call) | `level`: `1`=error, `2`=warn, `3`=info, `4`=debug |
| `resonance.kv_get` | `(key_ptr, key_len, out_ptr, out_cap) -> i32` | `permissions.kv_storage = true` | Bytes written (`>= 0`), `-1` if missing, `-4` if buffer too small, `-2` if denied/error |
| `resonance.kv_set` | `(key_ptr, key_len, val_ptr, val_len) -> i32` | `permissions.kv_storage = true` | `0` on success, `-2` if denied/quota exceeded |
| `resonance.http_request` | `(req_ptr, req_len, out_ptr, out_cap) -> i32` | `allowed_hosts` / `allow_lan` | Bytes written (`>= 0`) of JSON `HostHttpResponse`, `-4` if buffer too small, `-2` if blocked/error |
| `resonance.blob_len` | `(key_ptr: i32, key_len: i32) -> i32` | Scoped to plugin or zone instance | Total byte length (`>= 0`) of uploaded binary asset `key`, `-1` if not uploaded, `-2` on error |
| `resonance.blob_read` | `(key_ptr: i32, key_len: i32, offset: i32, out_ptr: i32, out_cap: i32) -> i32` | Scoped to plugin or zone instance | Bytes copied (`>= 0`) from byte `offset` into guest memory, `-1` if missing, `-2` on error |
| `resonance.dsp_fft_f64` | `(re_ptr, im_ptr, n, inverse) -> i32` | Native 64-bit FFT intrinsic (fuel-charged) | In-place radix-2 Cooley-Tukey 64-bit FFT (`n` power of 2, `1..=65536`; `inverse != 0` computes scaled IFFT `1/N`). Returns `0` on success, `-2` on invalid params/OOB. |
| `resonance.dsp_convolve_f64` | `(sig_ptr, sig_len, ir_ptr, ir_len, out_ptr) -> i32` | Native 64-bit FFT convolution intrinsic (fuel-charged) | Computes full linear convolution (`sig_len + ir_len - 1` samples, max `131072`) via native partitioned overlap-add FFT into `out_ptr`. Returns samples written (`>= 0`), or `-2` on error. |
| `resonance.dsp_biquad_coeffs` | `(kind: i32, sr: f64, freq: f64, gain_db: f64, q: f64, out_ptr: i32) -> i32` | Native 64-bit biquad intrinsic | Writes Audio EQ Cookbook `[b0, b1, b2, a1, a2]` into `out_ptr`. Returns `0` on success, `-2` on invalid params/OOB. |
| `resonance.dsp_biquad_response` | `(coeffs_ptr: i32, num_sec: i32, sr: f64, freqs_ptr: i32, out_db_ptr: i32, num_freqs: i32) -> i32` | Native 64-bit biquad response intrinsic | Evaluates combined magnitude response (dB) of up to 64 cascaded biquads over up to 2,048 frequencies. Returns `0` on success, `-2` on invalid params/OOB. |
| `resonance.net_ssdp_discover` | `(st_ptr, st_len, timeout_ms, out_ptr, out_cap) -> i32` | `permissions.allow_lan = true` | Bytes written (`>= 0`) of JSON `HostSsdpEntry[]`, `-4` if buffer too small, `-2` on error. |
| `resonance.net_mdns_discover` | `(svc_ptr, svc_len, timeout_ms, out_ptr, out_cap) -> i32` | `permissions.allow_lan = true` | Bytes written (`>= 0`) of JSON `HostMdnsEntry[]`, `-4` if buffer too small, `-2` on error. |
| `resonance.net_tcp_connect` | `(host_ptr, host_len, port, use_tls, insecure_lan_tls, timeout_ms) -> i32` | `allowed_hosts` / `allow_lan` | Handle (`>= 1`) on success, `-2` on error (max `32` open TCP sockets/plugin). |
| `resonance.net_tcp_write` | `(handle: i32, ptr: i32, len: i32) -> i32` | Active TCP handle | Writes up to `512 KiB` to a managed TCP/TLS stream. Returns bytes written (`>= 0`), `-2` on error. |
| `resonance.net_tcp_read` | `(handle: i32, out_ptr: i32, out_cap: i32, timeout_ms: i32) -> i32` | Active TCP handle | Reads framed LAN TCP/TLS data (`> 0` bytes read, `0` = EOF, `-3` = timeout, `-2` = error). |
| `resonance.net_tcp_close` | `(handle: i32) -> i32` | Active TCP handle | Closes a managed TCP/TLS handle (`0` on success, `-2` on error). |
| `resonance.net_udp_bind` | `(local_port: i32) -> i32` | `permissions.allow_lan = true` | Binds a managed LAN UDP socket (`local_port` `0..=65535`; `0` = ephemeral). Returns handle (`>= 1`) on success, `-2` on error (max `32` open UDP sockets/plugin). |
| `resonance.net_udp_local_port` | `(handle: i32) -> i32` | Active UDP handle | Returns the bound UDP port (`1..=65535`), or `-2` on error. |
| `resonance.net_udp_send` | `(handle: i32, host_ptr: i32, host_len: i32, port: i32, data_ptr: i32, data_len: i32) -> i32` | Active UDP handle (`allow_lan = true`) | Sends a UDP datagram (max `65,507` bytes) to a validated LAN/allowlisted host. Returns bytes sent (`>= 0`), `-2` on error. |
| `resonance.net_udp_close` | `(handle: i32) -> i32` | Active UDP handle | Closes a managed UDP socket (`0` on success, `-2` on error). |
| `resonance.audio_pump_start` / `audio_pump_control` / `audio_pump_status` | `(cfg_ptr: i32, cfg_len: i32) -> i32` / `(pump_id: i32, op: i32, arg: i64) -> i32` / `(pump_id: i32, out_ptr: i32, out_cap: i32) -> i32` | `permissions.allow_lan = true` | Host-paced real-time audio pump (max `8` concurrent pumps/plugin; `audio_pump_start` returns pump ID `>= 1`, `-422` if `BitPerfectBlocked`, `-2` on error; `audio_pump_control` `op`: `1`=pause, `2`=resume, `3`=seek_frame, `4`=stop; `audio_pump_status` returns bytes written `>= 0`, `-4` if `out_cap` is too small, `-2` on error). |

`resonance.http_request` request & response JSON:

```json
// Request
{
  "method": "GET",
  "url": "https://api.example.com/v1/tracks?q=miles",
  "headers": { "Authorization": "Bearer ..." },
  "body": null
}

// Response
{
  "status": 200,
  "headers": { "content-type": "application/json" },
  "body": "{...}",
  "error": null
}
```

---

### 5.3 Audio DSP Capability (`audio_dsp`)

An `audio_dsp` plugin must export **at least one** of `res_dsp_process_f64` (in-place same-rate/same-channel processing) or `res_dsp_transform_f64` (variable sample rate / variable channel count transform):

| Export | Signature | Description |
| --- | --- | --- |
| `res_dsp_process_f64` | `(buf_ptr: i32, frames: i32, channels: i32, sample_rate: i32) -> i32` | **In-place DSP.** Process `frames * channels` interleaved `f64` samples (`[-1.0, +1.0]`) in-place at `buf_ptr`. Return `0` on success. |
| `res_dsp_negotiate_output` | `(in_rate: i32, in_channels: i32, in_bit_depth: i32, out_ptr: i32, out_cap: i32) -> i32` | **Optional format negotiation.** Write UTF-8 JSON `{"sample_rate": 88200, "channels": 2, "bit_depth": 24}` into `out_ptr` and return byte count written (`>= 0`). Resonance validates `sample_rate` (`8_000..=1_536_000 Hz`), `channels` (`1..=16`), and `bit_depth` (`16`, `24`, or `32`), locks the hardware DAC to the final negotiated chain format, and propagates the negotiated output format into `res_dsp_configure` of downstream stages. |
| `res_dsp_transform_f64` | `(in_ptr: i32, in_frames: i32, in_channels: i32, in_rate: i32, out_ptr: i32, out_cap_frames: i32) -> i32` | **Variable-rate / variable-channel DSP.** Read `in_frames * in_channels` interleaved `f64` samples from `in_ptr`, write up to `out_cap_frames * out_channels` interleaved `f64` samples to `out_ptr`, and return the number of output frames written (`>= 0`), or negative on error. Ideal for upsampling/SRC, stereo-to-mono downmix, channel swapping, and multi-way speaker crossovers. |
| `res_dsp_configure` | `(cfg_ptr: i32, cfg_len: i32) -> i32` | Optional. Receives UTF-8 JSON `{"sample_rate": 96000, "channels": 2, "bit_depth": 24, "settings": {...}}`. Called before playback and whenever settings or blobs change. Return `0` on success. |
| `res_dsp_reset` | `()` | Optional. Clear filter delay lines / overlap-add tails on track change or seek. |
| `res_dsp_describe_stage` | `(out_ptr: i32, out_cap: i32) -> i32` | Optional. Write short UTF-8 description for Resonance's Signal Path panel; return byte count written. |

> **Bit-Perfect Bypass:** When zero `audio_dsp` stages are active on a zone (or when Bit-Perfect Mode is enabled), Resonance never promotes samples to `f64` and never invokes any DSP code — integer PCM flows bit-for-bit untouched to your DAC.

---

### 5.4 Music Source Capability (`music_source`)

Music Source plugins export a single JSON-RPC entry point:

```text
res_source_call(req_ptr: i32, req_len: i32) -> i64
```

The return `i64` packs `(resp_ptr << 32) | resp_len` pointing to a UTF-8 JSON response in linear memory. Resonance merges the plugin's current settings (including decrypted secrets) into `request.settings` automatically before every call.

| `op` | Request Fields | Expected Response JSON |
| --- | --- | --- |
| `test_connection` | `{"op": "test_connection", "settings": {...}}` | `{"ok": true, "message": "Connected", "account": "user@example.com"}` |
| `search` | `{"op": "search", "query": "Miles Davis", "limit": 50, "settings": {...}}` | `{"tracks": [PluginSourceTrack, ...]}` |
| `list_catalog` | `{"op": "list_catalog", "cursor": null, "limit": 100, "mode": "incremental" \| "full", "settings": {...}}` | `{"tracks": [PluginSourceTrack, ...], "next_cursor": null}` |
| `resolve_stream` | `{"op": "resolve_stream", "external_track_id": "trk-99", "settings": {...}}` | `{"stream_url": "https://...", "headers": {...}}` **or** `{"inline_base64": "..."}` |
| `list_playlists` *(optional)* | `{"op": "list_playlists", "settings": {...}}` | `{"playlists": [{"external_id" \| "id": "pl-1", "name" \| "title": "Favorites", "description": "...", "track_count": 42, "duration_ms": 1800000}]}` |
| `get_playlist_tracks` *(optional)* | `{"op": "get_playlist_tracks", "playlist_id": "pl-1", "settings": {...}}` | `{"name": "Favorites", "description": "...", "tracks": [PluginSourceTrack, ...]}` |

**`PluginSourceTrack` JSON schema** (items with empty `external_id` are skipped):

```json
{
  "external_id": "trk-99",
  "title": "So What",
  "artist": "Miles Davis",
  "album": "Kind of Blue",
  "track_number": 1,
  "disc_number": 1,
  "duration_ms": 562000,
  "year": 1959,
  "genre": "Jazz",
  "codec": "flac",
  "sample_rate": 96000,
  "bit_depth": 24,
  "channels": 2,
  "file_size_bytes": 184231040,
  "artwork_url": "https://music.example.com/art/alb-1"
}
```

- Required: `external_id` (non-empty string).
- Defaults when omitted: `title` = `"Untitled"`, `artist` = `"Unknown Artist"`, `album` = `"Unknown Album"`, `codec` = `"unknown"` (parsed via `AudioCodec`: `flac`, `alac`, `wav`, `aiff`, `dsd`, `wav_pack`/`wavpack`, `mp3`, `aac`, `ogg_vorbis`, `opus`), `sample_rate` = `44100`, `bit_depth` = `16`, `channels` = `2`, `duration_ms` = `0`, `file_size_bytes` = `0`; optional nullable fields: `track_number`, `disc_number`, `year`, `genre`, `artwork_url`.

Every `stream_url` returned by `resolve_stream` is validated by Resonance's SSRF & `allowed_hosts` firewall before the host downloads the unmodified lossless bytes and streams them to local DACs or any network renderer (UPnP, OpenHome, SlimProto, Sonos, Cast, AirPlay, MPD, Resonance Bridge, or plugin renderers).

Synced tracks are stored in Resonance's library under `plugin://<plugin_id>/<external_track_id>` and behave identically to local and NAS tracks — including full Bit-Perfect Mode support when no DSP plugins are enabled.

---

### 5.5 Renderer Protocol Capability (`renderer_protocol`)

Renderer Protocol plugins export a single JSON-RPC entry point:

```text
res_renderer_call(req_ptr: i32, req_len: i32) -> i64
```

| `op` | Request Fields | Expected Response JSON |
| --- | --- | --- |
| `discover` | `{"op": "discover", "settings": {...}}` | `{"devices": [{"id": "dev-1", "name": "Living Room", "address": "http://192.168.1.50:9000", "manufacturer": "...", "model": "...", "capabilities": {...}}]}` — optional per-device sync & capability fields: `native_group_sync` (`bool`), `audio_latency_ms`, `position_resolution_ms`, `seek_resolution_ms`, `position_reporting_lead_ms`, `supports_prepare` |
| `load_and_play` | `{"op": "load_and_play", "device_id": "...", "address": "...", "stream": {"url": "...", "raw_stream_url": "...", "lossless_wav_url": "...", "artwork_url": "...", "mime_type": "...", "effective_sample_rate": 44100, "effective_bit_depth": 16, "effective_channels": 2, "track": {...}}, "settings": {...}}` | `{"ok": true, "audio_latency_ms": 2000}` — optional failure/signal-path/volume/timing fields: `bit_perfect_blocked`, `error`, `signal_path_modified`, `signal_path_detail`, `output_sample_rate`, `output_bit_depth`, `output_codec`, `conversion_stage_name`, `conversion_stage_detail`, `volume_attenuated`, `volume`, `muted`, `supports_prepare`, `native_group_sync`, `position_resolution_ms`, `seek_resolution_ms`, `position_reporting_lead_ms` |
| `prepare` *(optional)* | Same payload as `load_and_play` (invoked when `"supports_prepare": true`) | Same response as `load_and_play`; queues/arms playback silently without emitting audio until `trigger_prepared` |
| `trigger_prepared` *(optional)* | `{"op": "trigger_prepared", "device_id": "...", "address": "...", "settings": {...}}` | `{"ok": true}` — starts a previously prepared stream (falls back to `resume` if unimplemented); also accepts optional live timing updates (`audio_latency_ms`, `position_resolution_ms`, `seek_resolution_ms`, `position_reporting_lead_ms`, `supports_prepare`, `native_group_sync`) |
| `pause` / `resume` / `stop` | `{"op": "pause", "device_id": "...", "address": "...", "settings": {...}}` | `{"ok": true}` (`resume` also accepts optional live timing updates such as `"audio_latency_ms"`) |
| `seek` | `{"op": "seek", "device_id": "...", "address": "...", "position_ms": 15000, "settings": {...}}` | `{"ok": true}` |
| `set_volume` | `{"op": "set_volume", "device_id": "...", "address": "...", "volume": 75, "settings": {...}}` | `{"ok": true}` — optional attenuation telemetry: `volume_attenuated`, `volume`, `muted` |
| `set_mute` | `{"op": "set_mute", "device_id": "...", "address": "...", "muted": true, "settings": {...}}` | `{"ok": true}` — optional attenuation telemetry: `volume_attenuated`, `volume`, `muted` |
| `poll_state` | `{"op": "poll_state", "device_id": "...", "address": "...", "settings": {...}}` | `{"status": "playing", "position_ms": 15000, "duration_ms": 240000, "hardware_volume": 75, "muted": false, "volume_attenuated": false, "track_finished": false, "gapless_advanced": false, "audio_latency_ms": 2000}` (optional fields omitted when unknown; also accepts live timing updates `position_resolution_ms`, `seek_resolution_ms`, `position_reporting_lead_ms`, `supports_prepare`, `native_group_sync`) |
| `poll_clock` *(optional)* | `{"op": "poll_clock", "device_id": "...", "address": "...", "settings": {...}}` | `{"status": "playing", "position_ms": 15000, "audio_latency_ms": 2000, "position_reporting_lead_ms": 200}` — lightweight clock-only poll skipping volume/mute queries (falls back to `poll_state` if unsupported; also accepts live timing updates) |
| `join_group` *(optional)* | `{"op": "join_group", "device_id": "...", "address": "...", "coordinator_id": "<raw discover id>", "settings": {...}}` | `{"ok": true}` — bonds a follower speaker in hardware to `coordinator_id` (used when `discover` sets `"native_group_sync": true`, e.g. Sonos `x-rincon:`) |
| `leave_group` *(optional)* | `{"op": "leave_group", "device_id": "...", "address": "...", "settings": {...}}` | `{"ok": true}` — releases a speaker back to standalone coordinator ownership (e.g. Sonos `BecomeCoordinatorOfStandaloneGroup`); **must be idempotent** when already standalone |

**Native Hardware Group Sync & Error Contract Details:**
- Discovered devices automatically appear as standard zones (`renderer_kind = "plugin"`, zone ID `plugin:<plugin_id>:<raw_id>`) in Resonance's Devices & Zones UI, CLI, and REST API. Reporting optional timing fields (`audio_latency_ms`, `position_resolution_ms`, `seek_resolution_ms`, `position_reporting_lead_ms`) lets Resonance align solo VU/spectrum meters accurately to acoustic output.
- **Native hardware bonding (`native_group_sync`)**: When a discovered device sets `"native_group_sync": true`, the host automatically appends `"native-group-sync"` to `capabilities.protocol_info` (official Sonos also includes `"sonos-native-group"`) and maps the zone to `SyncGroupDomain::NativeEcosystem` scoped to that plugin ID. Resonance then allows grouping 2+ zones from that plugin (cross-protocol groups and plugins without `"native_group_sync": true` are rejected with `400 Bad Request`).
  - `join_group` receives `"coordinator_id"` set to the coordinator's **raw `"id"` from `discover`** (`native_group_member_id`, e.g. `uuid:RINCON_...`), **not** the full Resonance zone ID `plugin:<plugin_id>:<raw_id>`.
  - Before bonding followers, Resonance calls `leave_group` on the coordinator itself to ensure it is standalone, then calls `join_group` on each follower; if any follower fails to bond, Resonance rolls back previously bonded followers via `leave_group` and aborts playback cleanly. `leave_group` is also called on member replacement and group disband, so implementations must tolerate speakers that are already standalone (e.g. Sonos ignores UPnP error `701`).
- **Error reporting (`ok: false`)**: Always include a non-empty `"error"` string whenever returning `"ok": false` (plus `"bit_perfect_blocked": true` to surface HTTP `422 BitPerfectBlocked`). The host unconditionally raises an error when `"error"` is non-empty, whereas bare `{"ok": false}` without `"error"` is checked on `load_and_play`, `prepare`, `set_volume`, `set_mute`, `poll_clock`, `join_group`, and `leave_group`, but treated as `Ok(())` on `pause`, `resume`, `stop`, and `seek`.

Renderer protocol plugins that drive a sample-clocked UDP stream via `resonance.audio_pump_start` (which supports optional `"start_paused": true` for silent `prepare`) **must** export `res_renderer_encode_packet` (even when `source_pcm_f32: true` selects the streaming float path), and may optionally export the streaming float conversion triplet:
- `res_renderer_encode_packet(session_id: i32, seq: i32, rtp_ts: i32, pcm_ptr: i32, pcm_len: i32, out_ptr: i32, out_cap: i32) -> i32` — **required** for `audio_pump_start`; encodes direct bit-exact integer PCM packets.
- `res_renderer_stream_init(src_rate: i32, src_bits: i32, dst_rate: i32, dst_bits: i32, frames_per_packet: i32) -> i32` (`0` = ok, `-44100` = `BitPerfectBlocked`), `res_renderer_stream_push_f32(ptr: i32, frame_count: i32) -> i32` (interleaved stereo `f32` frames at `ptr`, fed in `PUSH_BATCH_FRAMES = 2048` batches), and `res_renderer_stream_pull_packet(session_id: i32, seq: i32, rtp_ts: i32, flush: i32, out_ptr: i32, out_cap: i32) -> i32` — optional stateful in-WASM streaming packet conversion when `source_pcm_f32: true`.

**Audio pump limits & host signal-path tracking:**
- Streams source audio into a disk-backed anonymous tempfile (`StreamingPumpDecoder`, max `256 MiB`) with WAV header finalization and accurate seek pre-roll trimming, enforces `frames_per_packet` `1..=4096`, `8_000..=768_000 Hz`, 2 channels, 16-bit target packets, and gives the packet encoder a `25_000_000` instruction fuel floor per packet (up to `8` concurrent pumps per plugin).
- If the host must upmix mono input to stereo or decode via float conversion for the pump, the host tracks that alteration internally on the managed audio pump (not in the guest-visible `audio_pump_status` JSON payload) and automatically reflects it in the zone's `SignalPath` so non-bit-perfect processing is always disclosed accurately.

---

### 5.6 Metadata Provider Capability (`metadata_provider`)

Metadata Provider plugins supply additional lyrics providers for the Lyrics view (`GET /api/v1/tracks/{id}/lyrics`) as well as extra artist/album editorial sections and photo galleries (for example from Wikipedia, Wikimedia Commons, or Discogs) for the About view (`GET /api/v1/tracks/{id}/now-playing`).

Metadata Provider plugins export a single JSON-RPC entry point:

```text
res_metadata_call(req_ptr: i32, req_len: i32) -> i64
```

Plugins may implement any subset of the ops below; returning `{"unsupported": true}` or `{"found": false}` for unimplemented ops is treated cleanly as no data.

| `op` | Request Fields | Expected Response JSON |
| --- | --- | --- |
| `test_connection` | `{"op": "test_connection", "settings": {...}}` | `{"ok": true, "message": "Connected"}` |
| `fetch_lyrics` | `{"op": "fetch_lyrics", "track": {"id", "title", "artist", "album", "duration_ms", "year", "track_number", "isrc", "musicbrainz_recording_id"}, "settings": {...}}` | `{"found": true, "synced_lyrics": "[00:01.00]...", "plain_lyrics": "...", "attribution": "...", "source_url": "https://..."}` |
| `fetch_artist_info` | `{"op": "fetch_artist_info", "artist": {"id", "name", "album_title", "musicbrainz_artist_id"}, "settings": {...}}` | `{"found": true, "bio": "...", "similar_artists": [...], "sections": [{"title", "body", "source_url", "attribution"}], "images": [{"url", "caption", "attribution", "license", "source_url"}]}` |
| `fetch_album_info` | `{"op": "fetch_album_info", "album": {"id", "title", "artist", "year", "musicbrainz_release_id"}, "settings": {...}}` | `{"found": true, "album_notes": "...", "record_label": "...", "catalog_number": "...", "release_date": "...", "sections": [...], "images": [...]}` |

**Security & Cache Isolation for `metadata_provider` Plugins:**
- **Separate Database & Media Directory**: Untrusted plugin lyrics, editorial text, and gallery images are stored in an isolated cache database (`<plugins_dir>/metadata_cache/metadata_cache.db`) and image directory (`<plugins_dir>/metadata_cache/images/<plugin_id>/`)—completely separate from Resonance's core library database (`resonance.db`) and core cover art cache.
- **Host-Proxied Image Sanitization**: Clients never fetch external URLs returned by plugins. The server validates every image URL against `permissions.allowed_hosts` and the SSRF firewall, rejects SVGs/HTML/XML and images exceeding `4096×4096` (`16 MP`) or `4 MiB`, strips all EXIF/embedded metadata by decoding and freshly re-encoding to JPEG or PNG (max `1600px` edge), and serves cached images strictly via `GET /api/v1/plugin-media/{id}` with `X-Content-Type-Options: nosniff` and `Content-Security-Policy: default-src 'none'; sandbox`.
- **Plain-Text & URL Sanitization**: All returned headings, bodies, captions, and attributions are stripped of HTML tags and control characters and bounded in length. `source_url` links allow `http://` and `https://` only.
- **Rate-Limit Backoff**: When an upstream API responds with HTTP `429` or `503` (or an API-level throttle error), a plugin can return `{"found": false, "rate_limited": true, "retry_after_secs": 60, "message": "..."}` (and `{"ok": false, "rate_limited": true, "retry_after_secs": 60, "message": "..."}` from `test_connection`). The host pauses calls to that plugin for `retry_after_secs` (clamped to `10..=600` seconds) without writing a 24-hour negative cache entry.
- **Quotas & Automatic Cleanup**: Per-plugin entry caps (`1,024` entries), TTL expiration (7 days positive / 24 hours negative), and disk quotas (`64 MiB` per plugin, `256 MiB` total) prevent unbounded growth. Clearing a plugin's cache (`DELETE /api/v1/plugins/{id}/metadata/cache`) or uninstalling it deletes all its cached rows and image files immediately.

---

### 5.7 Discover Provider Capability (`discover_provider`)

Discover Provider plugins contribute external recommendation shelves to the Discover view (`GET /api/v1/discover`), such as `#NowPlaying` feeds from federated Mastodon instances, community charts, or external discovery APIs. Resonance automatically matches returned items against artists, albums, and tracks already in the user's library.

Discover Provider plugins export a single JSON-RPC entry point:

```text
res_discover_call(req_ptr: i32, req_len: i32) -> i64
```

| `op` | Request Fields | Expected Response JSON |
| --- | --- | --- |
| `test_connection` | `{"op": "test_connection", "settings": {...}}` | `{"ok": true, "message": "Connected", "account": "..."}` |
| `fetch_discover` | `{"op": "fetch_discover", "context": {"lens", "limit", "top_artists": [...], "top_genres": [...]}, "settings": {...}}` | `{"shelves": [{"title", "subtitle", "items": [{"artist", "title", "album", "reason", "author", "source_url", "image_url"}]}]}` |

- **Caching, Bounds & Sanitization**: Each plugin may contribute up to `4` shelves × `24` items per call (with a `12s` RPC timeout). Non-empty shelves are cached in the isolated plugin metadata cache for 15 minutes per lens (`180s` TTL for empty responses; `?refresh=true` forces a fresh fetch). All strings are plain-text sanitized, `source_url` allows `http://`/`https://` only, and optional `image_url` entries are validated against `allowed_hosts`, re-encoded, and served via `GET /api/v1/plugin-media/{id}`.
- **Federated / Custom Hosts**: For any network-capable plugin, configuring a `server_url`, `instance_url`, `base_url`, or `url` setting automatically adds that public hostname to the plugin's effective `allowed_hosts` while still blocking private/LAN addresses (unless `allow_lan = true`) and cloud metadata endpoints.
- **Bit-Perfect Safe**: `discover_provider` plugins never touch the audio path (`affects_bit_perfect = false`).

---

### 5.8 Playback Observer Capability (`playback_observer`)

Playback Observer plugins receive asynchronous notifications about listening activity for scrobbling (e.g. Last.fm, Libre.fm, Maloja) or external listening logs without touching audio playback.

Playback Observer plugins export a single JSON-RPC entry point:

```text
res_event_call(req_ptr: i32, req_len: i32) -> i64
```

| `op` | Request Fields | Expected Response JSON |
| --- | --- | --- |
| `test_connection` | `{"op": "test_connection", "settings": {...}}` | `{"ok": true, "message": "Connected", "account": "..."}` |
| `now_playing` | `{"op": "now_playing", "zone_id", "started_at", "track": {"id", "title", "artist", "album", "track_number", "disc_number", "duration_ms", "year", "genre", "isrc", "musicbrainz_recording_id"}, "settings": {...}}` | `{"ok": true}` |
| `scrobble` | `{"op": "scrobble", "zone_id", "started_at", "ended_at", "listened_ms", "track_duration_ms", "completed", "skipped_early", "explicit_start", "track": {...}, "settings": {...}}` | `{"ok": true}` |
| `feedback` | `{"op": "feedback", "action": "love" \| "dismiss" \| "snooze" \| "clear", "track": {...}, "settings": {...}}` | `{"ok": true}` |

- **Non-Blocking Dispatch**: Events are dispatched fire-and-forget on a bounded async worker pool with a 10-second timeout per plugin and rate-limit cooldown support (`rate_limited: true, retry_after_secs`). Slow or offline observers never stall playback or affect bit-perfect guarantees (`affects_bit_perfect = false`).
- **Offline Retry Queue**: Observers that declare `kv_storage = true` can buffer failed scrobbles in `plugin_kv` and flush them on subsequent `now_playing` or `scrobble` events (see `plugins/lastfm/`).

---

## 6. Quick Start: Writing Rust Plugins with `resonance-plugin-sdk`

1. Install the WebAssembly target once:
   ```bash
   rustup target add wasm32-unknown-unknown
   ```
2. Create a `cdylib` crate depending on `resonance-plugin-sdk`:
   ```toml
   [package]
   name = "my-convolution-plugin"
   version = "0.1.0"
   edition = "2024"

   [lib]
   crate-type = ["cdylib"]

   [dependencies]
   resonance-plugin-sdk = { path = "../resonance/crates/resonance-plugin-sdk" }
   serde_json = "1"
   ```
3. Use `export_plugin_core!()` and the SDK host helpers (`host::blob_read_all`, `host::dsp_convolve_f64`, `host::dsp_fft_f64`, `DspOutputFormat`):
   ```rust
   use resonance_plugin_sdk::{DspConfigurePayload, DspOutputFormat, export_plugin_core, host};

   export_plugin_core!();

   #[unsafe(no_mangle)]
   pub extern "C" fn res_dsp_negotiate_output(
       in_rate: i32,
       in_channels: i32,
       in_bit_depth: i32,
       out_ptr: i32,
       out_cap: i32,
   ) -> i32 {
       let fmt = DspOutputFormat {
           sample_rate: (in_rate as u32).saturating_mul(2).min(768_000),
           channels: in_channels as u8,
           bit_depth: in_bit_depth as u8,
       };
       let json = serde_json::to_vec(&fmt).unwrap_or_default();
       let n = json.len().min(out_cap.max(0) as usize);
       unsafe { std::ptr::copy_nonoverlapping(json.as_ptr(), out_ptr as *mut u8, n) };
       n as i32
   }

   #[unsafe(no_mangle)]
   pub extern "C" fn res_dsp_configure(ptr: i32, len: i32) -> i32 {
       let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
       if let Ok(_cfg) = serde_json::from_slice::<DspConfigurePayload>(slice) {
           // Read an uploaded binary filter/IR file (key = "ir_file") from the sandbox host:
           if let Some(_ir_bytes) = host::blob_read_all("ir_file") {
               // Parse WAV/f64 impulse taps and prepare overlap-add buffers...
           }
           0
       } else {
           -1
       }
   }

   // Inside res_dsp_process_f64 / res_dsp_transform_f64, invoke native host-accelerated 64-bit FFT:
   //   host::dsp_convolve_f64(&channel_block, &ir_taps, &mut conv_out);
   //   host::dsp_fft_f64(&mut re, &mut im, false);
   ```
4. Compile and package into a single shareable `.rplugin` archive:
   ```bash
   cargo build --release --target wasm32-unknown-unknown
   cp target/wasm32-unknown-unknown/release/my_convolution_plugin.wasm ./bundle/plugin.wasm
   resonance-cli plugin pack ./bundle ./my-convolution.rplugin
   ```
5. Install and attach to a specific zone via GUI (**Settings → Plugins → Per-Zone Audio Processing**) or CLI:
   ```bash
   resonance-cli plugin install ./my-convolution.rplugin
   resonance-cli plugin zone-add <ZONE_ID> com.example.my-convolution --allow-non-bit-perfect
   resonance-cli plugin zone-upload-file <ZONE_ID> <INSTANCE_ID> ir_file ./room_48k.wav
   ```

### 6.1 Writing Plugins in Other Languages (Non-Rust WASM)

Because Resonance loads standard `wasm32` modules against Plugin ABI v1, you do not have to write plugins in Rust. Any compiler that produces a freestanding (WASI-free) `wasm32` module works:

- **No WASI or JS imports**: Resonance's sandbox links only the `"resonance"` host module (no `wasi_snapshot_preview1`, no `env`, no JS shims). Modules with WASI imports are rejected at install time.
- **Required exports**: Export linear `memory`, `res_api_version() -> i32` (returning `1`), `res_alloc(len: i32) -> i32` (8-byte aligned for `f64` audio buffers), and the entrypoints for your declared capability (`audio_dsp`, `music_source`, `renderer_protocol`, `metadata_provider`, `discover_provider`, or `playback_observer`).
- **JSON RPC return convention**: `res_source_call`, `res_renderer_call`, `res_metadata_call`, `res_discover_call`, `res_event_call`, `res_ui_evaluate`, and `res_ui_action` pack their response slice as `((uint64_t)(uint32_t)ptr << 32) | (uint32_t)len` in an `i64`.

| Language | Target / Compiler | Imports & Exports | Notes |
| --- | --- | --- | --- |
| **C / C++** | `clang --target=wasm32 -O2 -nostdlib -Wl,--no-entry -Wl,--export-dynamic` | `__attribute__((import_module("resonance"), import_name("...")))`, `__attribute__((export_name("...")))` | Small binaries with predictable memory and fuel usage; well suited for DSP. |
| **Zig** | `zig build-exe -target wasm32-freestanding -O ReleaseSmall -fno-entry -rdynamic` | `extern "resonance" fn ...`, `export fn ...` | Native freestanding `wasm32` target with no WASI dependency. |
| **Go (TinyGo)** | `tinygo build -target=wasm-unknown -no-debug -o plugin.wasm` *(TinyGo 0.34+)* | `//go:wasmimport resonance <name>`, `//go:wasmexport <name>` | Standard `go build` (`GOOS=wasip1`) emits `wasi_snapshot_preview1` imports and will not load; use TinyGo's `wasm-unknown` target instead. Best suited for `music_source` and `renderer_protocol` plugins; avoid heap allocations inside `audio_dsp` hot loops. |
| **AssemblyScript** | `asc plugin.ts -o plugin.wasm --optimize --runtime stub` | `@external("resonance", "...")`, `export function ...` | Use `--runtime stub` (or a minimal runtime) without WASI imports. |
| **WAT** | Hand-written `.wat` (packed directly by `resonance-cli plugin pack`) | `(import "resonance" "...")`, `(export "...")` | Used by several official DSP plugins in [`plugins/`](../plugins/). |

Minimal freestanding C example (in-place gain DSP):

```c
#include <stdint.h>

static uint8_t heap[64 * 1024] __attribute__((aligned(8)));
static uint32_t bump = 0;

__attribute__((export_name("res_api_version")))
int32_t res_api_version(void) { return 1; }

__attribute__((export_name("res_alloc")))
int32_t res_alloc(int32_t len) {
    uint32_t ptr = (bump + 7u) & ~7u;
    if (len < 0 || ptr + (uint32_t)len > sizeof(heap)) return 0;
    bump = ptr + (uint32_t)len;
    return (int32_t)(uintptr_t)&heap[ptr];
}

__attribute__((export_name("res_dsp_process_f64")))
int32_t res_dsp_process_f64(double *buf, int32_t frames, int32_t channels, int32_t sample_rate) {
    (void)sample_rate;
    int32_t total = frames * channels;
    for (int32_t i = 0; i < total; i++) buf[i] *= 0.5;
    return 0;
}
```

Minimal TinyGo export/import declarations (`tinygo build -target=wasm-unknown -no-debug -o plugin.wasm`):

```go
package main

//go:wasmimport resonance log
func hostLog(level int32, ptr, length int32)

//go:wasmexport res_api_version
func resApiVersion() int32 { return 1 }
```

Pack the resulting `plugin.wasm` alongside `manifest.toml` with `resonance-cli plugin pack ./my-plugin ./my-plugin.rplugin` and verify instantiation immediately via `resonance-cli plugin install`.

---

## 7. Declarative Plugin UI & Curve Plots

Plugins do not execute native GUI code. Instead, Plugin ABI v1 lets a plugin declare a `[ui]` layout in `manifest.toml` and export two optional JSON callbacks so the desktop app (and third-party clients) can render editors — such as a 10-band parametric EQ with draggable frequency-response curves, logarithmic sliders, band tables, and AutoEQ/REW preset import — consistently across local and remote connections.

### 7.1 Declarative `[ui]` Elements (`manifest.toml`)

- **`curve_plot`** — Interactive XY plot (`x_min`, `x_max`, `x_log`, `y_min`, `y_max`, `show_zero_line`, and draggable `handles` bound to `x_key`, `y_key`, optional `z_key` for mouse-wheel Q control, and optional `enabled_key`).
- **`action_bar`** — Row of plugin-defined action buttons (`primary` / `secondary` / `danger`) with optional `accepts_text_input = true` for pasting presets (e.g. AutoEQ, Equalizer APO, or REW text).
- **`slider`** — Continuous linear or logarithmic slider (`scale = "logarithmic"` is configured on the corresponding `[[settings]]` entry) with `-`/`+` steppers.
- **`table`** — Compact multi-column grid (e.g. 10-band EQ table: `Band | On | Type | Frequency | Gain | Q`).
- **`section`**, **`row`**, **`setting`**, **`text`** — Structured grouping and inline helper text.

### 7.2 Optional Declarative UI Exports & Biquad Host Intrinsics

| Symbol | Signature | Description |
| --- | --- | --- |
| `res_ui_evaluate` *(export)* | `(req_ptr: i32, req_len: i32) -> i64` | Receives `{"sample_rate": 48000, "settings": {...}}` and returns `(ptr << 32) \| len` UTF-8 JSON `{"plots": [PluginUiCurveData, ...]}`. All coordinates are finite-sanitized by the host before rendering. |
| `res_ui_action` *(export)* | `(req_ptr: i32, req_len: i32) -> i64` | Receives `{"action_id": "...", "input_text": "...", "settings": {...}}` and returns `{"ok": true, "message": "...", "settings": {...}}`. Returned settings are validated against the manifest schema, persisted, and hot-reloaded into the live DSP chain. |
| `resonance.dsp_biquad_coeffs` *(import)* | `(kind: i32, sr: f64, freq: f64, gain_db: f64, q: f64, out_ptr: i32) -> i32` | Native 64-bit Audio EQ Cookbook biquad coefficient designer (`0`=peaking, `1`=low_shelf, `2`=high_shelf, `3`=low_pass, `4`=high_pass, `5`=notch, `6`=band_pass, `7`=all_pass) writing `[b0, b1, b2, a1, a2]` into `out_ptr`. |
| `resonance.dsp_biquad_response` *(import)* | `(coeffs_ptr: i32, num_sec: i32, sr: f64, freqs_ptr: i32, out_db_ptr: i32, num_freqs: i32) -> i32` | Evaluates combined magnitude response (dB) of up to 64 cascaded biquads over up to 2,048 frequencies in native 64-bit Rust. |

> **Host Bridge Scope for UI Callbacks:** `res_ui_evaluate` (both global and per-zone) and per-zone `res_ui_action` (`execute_zone_dsp_ui_action`) run with a read-only blob host bridge (`DspBlobHostBridge`: `blob_len`/`blob_read`, DSP intrinsics, and `log` only — no network or KV writes). Global `res_ui_action` (`execute_plugin_ui_action`, used by sign-in flows like Jellyfin Quick Connect or Plex PIN linking) runs with the full `RuntimeHostBridge` (subject to the plugin's declared network/KV permissions).

---

## 8. Official Reference Plugins

Resonance ships 16 official standalone plugins under [`plugins/`](../plugins/). Each plugin is built against the same public WebAssembly ABI v1 available to third-party authors, with its own `manifest.toml`, source code, and `README.md`. None are enabled by default:

| Directory | Plugin ID | Capabilities | ABI Features Used | Description |
| --- | --- | --- | --- | --- |
| [`plugins/subsonic/`](../plugins/subsonic/) | `org.resonance.source.subsonic` | `music_source` *(Bit-Perfect Safe)* | `res_source_call`, `res_ui_action`, `http_request`, `kv_storage` | Bit-perfect lossless streaming (`/rest/stream?format=raw`) from **Subsonic / OpenSubsonic** servers (Navidrome, Gonic, Airsonic) via salted MD5 or API key. |
| [`plugins/jellyfin/`](../plugins/jellyfin/) | `org.resonance.source.jellyfin` | `music_source` *(Bit-Perfect Safe)* | `res_source_call`, `res_ui_action`, `http_request`, `kv_storage` | Bit-perfect lossless streaming (`/Audio/{id}/stream?static=true`) from **Jellyfin** with Username/Password or passwordless **Quick Connect** sign-in (zero API keys). |
| [`plugins/emby/`](../plugins/emby/) | `org.resonance.source.emby` | `music_source` *(Bit-Perfect Safe)* | `res_source_call`, `res_ui_action`, `http_request`, `kv_storage` | Bit-perfect lossless streaming (`/emby/Audio/{id}/stream?static=true`) from **Emby Server** using standard Emby username/password sign-in (zero API keys). |
| [`plugins/plex/`](../plugins/plex/) | `org.resonance.source.plex` | `music_source` *(Bit-Perfect Safe)* | `res_source_call`, `res_ui_action`, `http_request`, `kv_storage` | Bit-perfect direct file streaming (`/library/parts/...?download=1`) from **Plex Media Server** via official `plex.tv/link` PIN sign-in & automatic server discovery (zero API keys). |
| [`plugins/sonos/`](../plugins/sonos/) | `org.resonance.renderer.sonos` | `renderer_protocol` *(Bit-Perfect Safe)* | `res_renderer_call`, `res_ui_action`, `net_ssdp_discover`, `http_request`, `kv_storage` | Direct unmodified FLAC/ALAC/WAV/AIFF playback to **Sonos** speakers (S2 up to 24-bit/48 kHz, S1 up to 16-bit/48 kHz) with native `x-rincon:` hardware multi-room bonding and `ZoneGroupTopology`. |
| [`plugins/chromecast/`](../plugins/chromecast/) | `org.resonance.renderer.chromecast` | `renderer_protocol` *(Bit-Perfect Safe)* | `res_renderer_call`, `net_mdns_discover`, `net_tcp_*` (TLS), `kv_storage` | **Google Cast (`CastV2`)** TLS + Protobuf direct lossless FLAC/WAV streaming up to 24-bit/96 kHz. |
| [`plugins/airplay/`](../plugins/airplay/) | `org.resonance.renderer.airplay` | `renderer_protocol` *(Bit-Perfect Safe)* | `res_renderer_call`, `res_renderer_encode_packet`, `res_renderer_stream_*`, `net_mdns_discover`, `net_tcp_*`, `net_udp_*`, `audio_pump_*`, `kv_storage` | **AirPlay 1 (`RAOP`)** RTSP + pure-Rust 16-bit/44.1 kHz Apple Lossless (ALAC) over RTP; native 16/44.1 is bit-exact, optional in-WASM windowed-sinc downsampling + TPDF dither converts hi-res strictly to 44.1 kHz CD quality (never AAC, never <44.1 kHz). |
| [`plugins/wikipedia/`](../plugins/wikipedia/) | `org.resonance.metadata.wikipedia` | `metadata_provider` *(Bit-Perfect Safe)* | `res_metadata_call`, `res_ui_action`, `http_request` | Fetches artist and album photo galleries, attribution metadata, and summaries from **Wikipedia / Wikimedia Commons** for the Now Playing About screen. |
| [`plugins/mastodon-discover/`](../plugins/mastodon-discover/) | `org.resonance.discover.mastodon` | `discover_provider` *(Bit-Perfect Safe)* | `res_discover_call`, `res_ui_action`, `http_request` | Surfaces public `#NowPlaying` and music-tag feeds from any **Mastodon** instance on the Discover view and matches them against your library. |
| [`plugins/lastfm/`](../plugins/lastfm/) | `org.resonance.observer.lastfm` | `playback_observer` *(Bit-Perfect Safe)* | `res_event_call`, `res_ui_action`, `http_request`, `kv_storage` | Asynchronous **Last.fm** now-playing updates, scrobbling with offline KV retry queue, and love/unlove sync. |
| [`plugins/parametric-eq/`](../plugins/parametric-eq/) | `org.resonance.dsp.parametric-eq` | `audio_dsp` | `dsp_biquad_coeffs`, `dsp_biquad_response`, `[ui]` `curve_plot` + `table`, `res_ui_evaluate`, `res_ui_action` | 64-bit **10-Band Parametric Equalizer** (Peak, Low/High Shelf, Low/High Pass, Notch), interactive draggable GPU frequency-response curve (scroll wheel adjusts Q), automatic anti-clipping headroom preamp, and one-click AutoEQ / Equalizer APO / REW preset import. |
| [`plugins/software-volume/`](../plugins/software-volume/) | `org.resonance.dsp.software-volume` | `audio_dsp` | `res_dsp_process_f64` | 64-bit floating-point Software Volume (`0–100%` audio taper), Mute, and L/R Stereo Balance. |
| [`plugins/headphone-crossfeed/`](../plugins/headphone-crossfeed/) | `org.resonance.dsp.headphone-crossfeed` | `audio_dsp` | `res_dsp_process_f64` | 64-bit Bauer Stereophonic-to-Binaural (BS2B-style) Headphone Crossfeed with configurable cutoff frequency and blend level. |
| [`plugins/tone-eq/`](../plugins/tone-eq/) | `org.resonance.dsp.tone-eq` | `audio_dsp` | `res_dsp_process_f64` | 64-bit 2-Band Bass/Treble shelving EQ with digital headroom preamp. |
| [`plugins/upsampler/`](../plugins/upsampler/) | `org.resonance.dsp.upsampler` | `audio_dsp` | `res_dsp_negotiate_output`, `res_dsp_transform_f64` | 64-bit 2× Linear-Phase FIR Sample Rate Converter (e.g. `44.1 → 88.2 kHz`, `48 → 96 kHz`, `96 → 192 kHz`) with automatic DAC sample-rate negotiation. |
| [`plugins/convolution/`](../plugins/convolution/) | `org.resonance.dsp.convolution` | `audio_dsp` | `kind = "file"`, `blob_len`/`blob_read`, `dsp_convolve_f64` | 64-bit host-FFT-accelerated overlap-add FIR Convolution Engine for mono/stereo room correction & headphone filters from uploaded 16/24/32-bit PCM/float `.wav` or raw `f64` impulse files, with headroom preamp and dry/wet mix. |

Rebuild the standalone Rust WASM plugins or pack any plugin folder directly into a shareable `.rplugin` archive (or pack all of them with `./scripts/pack-plugins.sh`), or install them on demand from **Settings → Plugins** / CLI:

```bash
# Recompile all Rust WASM plugins from source
./scripts/build-wasm-plugins.sh

# Pack any standalone plugin directory directly into a shareable .rplugin archive
resonance-cli plugin pack plugins/subsonic dist/subsonic.rplugin
resonance-cli plugin pack plugins/jellyfin dist/jellyfin.rplugin
resonance-cli plugin pack plugins/parametric-eq dist/parametric-eq.rplugin
# Or pack all official plugins at once into dist/plugins/
./scripts/pack-plugins.sh

# Install from a packed .rplugin file or via the built-in official catalog
resonance-cli plugin install dist/subsonic.rplugin --enable
resonance-cli plugin install-reference org.resonance.source.plex
resonance-cli plugin install-reference org.resonance.metadata.wikipedia
resonance-cli plugin install-reference org.resonance.dsp.upsampler
resonance-cli plugin install-reference org.resonance.dsp.convolution

# Attach an independent ordered chain to one zone (leaving all other zones bit-perfect!)
resonance-cli plugin zone-add <ZONE_ID> org.resonance.dsp.parametric-eq --allow-non-bit-perfect
resonance-cli plugin zone-ui-action <ZONE_ID> <PEQ_INSTANCE_ID> import_autoeq --file ./hd650_autoeq.txt
resonance-cli plugin zone-ui-action <ZONE_ID> <PEQ_INSTANCE_ID> auto_headroom

# Inspect per-zone chain & live processing speed / clipping telemetry
resonance-cli plugin zone-dsp <ZONE_ID>
resonance-cli signal-path <ZONE_ID>

# Restore bit-perfect playback on one zone, or everywhere in one command:
resonance-cli plugin zone-bit-perfect <ZONE_ID> on
resonance-cli plugin bit-perfect on
```

---

## 9. Resource Budgets, Pagination & Performance Tips

Because plugins execute inside an interpreted WebAssembly sandbox (`wasmi`) with deterministic instruction fuel and memory ceilings, following a few simple patterns ensures smooth performance on large libraries and high-sample-rate audio:

| Resource | Default Host Limit | Notes |
| --- | --- | --- |
| **RPC fuel** (`res_source_call`, `res_renderer_call`, `res_metadata_call`, `res_discover_call`, `res_event_call`, `res_ui_evaluate`, `res_ui_action`) | `500,000,000` instructions / call (`500,000` floor) | Set `[limits] max_fuel_per_call` in `manifest.toml` (clamped by server `plugins.max_rpc_fuel_per_call`). |
| **DSP block fuel** (`res_dsp_process_f64`, `res_dsp_transform_f64`) | `100,000,000` instructions / block (`100,000` floor) | The host automatically chunks packets larger than **2,048 frames** into sequential sub-blocks, each with a fresh fuel budget. |
| **DSP configuration fuel** (`res_dsp_configure`) | `max(rpc_fuel, dsp_fuel)` (`2,000,000` floor) | One-time setup (e.g. decoding an uploaded `.wav` impulse response or computing 64 biquad sections) receives the full RPC fuel budget. |
| **Host import fuel charges** | `25k` KV (`kv_get`/`kv_set`) & `blob_read` · `50k` TCP/UDP I/O (`net_tcp_write`/`read`, `net_udp_send`) · `250k` HTTP & `net_tcp_connect` · `500k` SSDP/mDNS | Deterministic fuel charges on blocking/I/O host calls prevent tight-loop exhaustion; FFT/convolution intrinsics charge `O(N log N)`. Lightweight handle/query imports (`blob_len`, `net_tcp_close`, `net_udp_bind`/`local_port`/`close`, `audio_pump_*`) carry zero host fuel charge. |
| **Linear memory** | `32 MiB` default (`4..=64 MiB`) | Request only what you need via `[limits] max_memory_mb`. |
| **RPC / HTTP / blob buffers** | `4 MiB` RPC response, HTTP body, and single `blob_read` chunk | Host returns `-4` if an HTTP/status response exceeds the guest buffer; `64 MiB` in-memory LRU caches uploaded blobs. |
| **RPC concurrency & timeouts** | `32` global / `4` per-plugin RPC permits (`15s` wait) | `12s` timeout for `metadata_provider` / `discover_provider`, `10s` for `playback_observer`, `15s` HTTP request timeout. |
| **Source audio & artwork caps** | `512 MiB` max source track (`4`-track / `512 MiB` disk cache) | Remote album artwork fetches are capped at `8 MiB` per image with up to `6` concurrent downloads. |
| **Catalog sync pagination** | Up to `50,000` pages per sync | `sync_source` stops automatically when `next_cursor` is empty or stops advancing. |

### TLS Verification & Client Caching

- **Strict CA Verification by Default**: Outbound HTTPS requests via `resonance.http_request` and TLS sockets via `resonance.net_tcp_connect` verify server certificates against WebPKI roots by default.
- **Scoped `verify_tls = false`**: Setting `verify_tls = false` on a plugin only relaxes TLS certificate verification for private/loopback/link-local IPs, `.local`/`.lan`/`.home.arpa`/`.internal`/single-label LAN hostnames, or the user's configured `server_url`/`instance_url`/`base_url`/`url` host — never for third-party public domains (such as `plex.tv` or `*.plex.tv`).
- **Cached HTTP & TLS Pools**: `PluginHttpClients` maintains four cached `reqwest::Client` pools (`allow_lan` × `danger_accept_invalid_certs`) with a `15s` timeout, redirects disabled, and `ValidatingDnsResolver`; `net_tcp_connect` reuses two `OnceLock<TlsConnector>` instances (`VERIFIED` via `webpki_roots` and `LAN` self-signed verifier restricted strictly to private/LAN targets).

### Best Practices for Plugin Authors

- **Paginate `list_catalog` into modest pages**: Keep each `res_source_call` fast and well under the 4 MiB HTTP cap—for example 50–100 tracks per page for flat track endpoints (Jellyfin, Emby, Plex) or 5–10 albums per page when each album requires a follow-up detail request (Subsonic).
- **Avoid zero-filling large scratch buffers in WASM**: Use `resonance-plugin-sdk` host wrappers (which use `Vec::with_capacity` + `set_len`), and avoid `vec![0u8; 2 * 1024 * 1024]` inside loops—zeroing megabytes in an interpreted WASM VM burns millions of fuel instructions before real work even starts.
- **Borrow parsed JSON arrays instead of `.cloned()`**: Iterate over `Value::as_array().map(Vec::as_slice)` rather than cloning whole `Vec<Value>` payloads.
- **Offload heavy DSP math to host intrinsics**: Use `dsp_fft_f64`, `dsp_convolve_f64`, `dsp_biquad_coeffs`, and `dsp_biquad_response` for FFTs, long FIR convolution, and EQ response curves so they run in native compiled Rust with predictable `O(N log N)` fuel charges.
