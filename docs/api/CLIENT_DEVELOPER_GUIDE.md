# Building a Third-Party Resonance Client

Resonance Core separates library management, playback orchestration, and metadata enrichment from the user interface. Every capability of the desktop app is exposed through versioned **HTTP/JSON** endpoints, a **WebSocket** event stream, and **HTTP audio streaming**, so you can build clients for mobile, desktop, web, terminal, or embedded platforms without reverse-engineering internals.

> **Companion Specs**
> - OpenAPI 3.1 (Core): [`openapi.yaml`](./openapi.yaml) (`GET /api/v1/openapi.yaml`)
> - OpenAPI 3.1 (Bridge): [`bridge-openapi.yaml`](./bridge-openapi.yaml) (`GET /api/v1/bridge-openapi.yaml`)
> - REST Reference: [`REST_API.md`](./REST_API.md)
> - WebSocket Events: [`WEBSOCKET_EVENTS.md`](./WEBSOCKET_EVENTS.md)

---

## 1. Choose Your Client Architecture

A third-party Resonance client can operate in one or more of three complementary modes:

| Mode | What it does | Interfaces Used | Typical Use Cases |
|---|---|---|---|
| **1. Remote Controller** | Browse library, search, manage playlists, pick zones or groups, control playback on LAN DACs and streamers, and display lyrics, palettes, and Signal Path | `/api/v1/*` + `WS /api/v1/events` | Mobile remotes, web UIs, desktop apps, terminal/CLI tools, home-automation dashboards |
| **2. Local Streaming Player** | Streams audio bytes directly from Resonance Core to play on the client device itself (speakers, headphones, Bluetooth, or USB DAC) | `GET /stream/track/{id}.{ext}` (with HTTP `Range`) or `GET /stream/track/{id}/lossless.wav` | Listening directly on a phone, tablet, or laptop |
| **3. Native Bridge Endpoint** | Advertises `_resonance-bridge._tcp.local.` (default port `8766`) or registers ephemerally via `POST /api/v1/devices/manual` (`bridge://<token>@<client_ip>:<port>`), exposes the 4-route Bridge HTTP API v1 for discovery/status/stop, and serves RASP (`8766/udp` clock + `8768/tcp` PCM) so Resonance Core treats the device as a remotely controllable, sub-millisecond multi-room-syncable zone | Implements [`bridge-openapi.yaml`](./bridge-openapi.yaml) + [RASP v1 Binary Wire Protocol](./RASP_PROTOCOL.md) | Turning a single-board computer, Volumio 4 player, media appliance, or desktop/mobile client with a USB DAC into a synced room zone |

Many mobile and desktop clients combine **Mode 1 + Mode 2**: controlling network streamers on the LAN while also allowing playback on the local device. Clients that also want their local DAC to join multi-room RASP groups can start an ephemeral embedded `resonance-bridge` bound to their LAN IP and register it with Resonance Core via `POST /api/v1/devices/manual` with `{"description_url": "bridge://<token>@<client_ip>:<port>"}` (creating zones with IDs `bridge:<bridge_id>:<sanitized_device_id>`).

---

## 2. Startup & Live Synchronization Flow

```mermaid
sequenceDiagram
    participant App as Third-Party Client
    participant Core as Resonance Core (:8765)

    App->>Core: GET /api/v1/health
    Core-->>App: 200 { status: "ok", version: "0.1.0", api_version: 1, plugin_abi_version: 1, bit_perfect_enforced: true, lan_api_enabled: false }

    par Initial Snapshot
        App->>Core: GET /api/v1/zones
        App->>Core: GET /api/v1/albums
        App->>Core: GET /api/v1/artists
    end

    App->>Core: WS /api/v1/events
    Core-->>App: 101 Switching Protocols

    App->>Core: POST /api/v1/zones/{zone_id}/play-album { album_id }
    Core-->>App: 200 SignalPath (or 422 BitPerfectBlocked)
    Core-->>App: WS event: zone_state_changed
    Core-->>App: WS event: zone_queue_changed

    App->>Core: GET /api/v1/tracks/{track_id}/now-playing
    Core-->>App: 200 { lyrics, palette, artist_bio, album_notes, record_label... }

    loop While Playing
        Core-->>App: WS event: track_position_changed (~1 Hz)
        Note over App: Interpolate position locally between ticks for smooth lyrics & progress bar
    end
```

### Recommended Lifecycle
1. **Verify connectivity**: Call `GET /api/v1/health` first and present clear connection diagnostics if the server is unreachable (remote LAN clients require `server.enable_lan_api = true` on the server, and `Authorization: Bearer <token>` on REST calls / `?token=<token>` on WebSocket when `server.auth_token` is configured).
2. **Bootstrap over REST**: Fetch initial zones (`GET /api/v1/zones`), the active zone's queue (`GET /api/v1/zones/{id}/queue`), and library views. All primary collection endpoints (`/api/v1/albums`, `/artists`, `/tracks`, `/playlists`, `/zones`, `/devices`) accept `limit` and `offset` query parameters and return a paginated envelope (`{ "items": [...], "total": N, "limit": L, "offset": O, "has_more": bool }`) plus an `X-Total-Count` response header. Page forward while `has_more == true` instead of loading unbounded collections at once.
3. **Subscribe to WebSocket events**: Connect to `ws://<host>:8765/api/v1/events` and apply incremental updates (`zone_state_changed`, `zone_queue_changed`, `track_position_changed`, `signal_path_changed`, `library_scan_completed`, etc.). Keep the WebSocket write half open so your client replies to the server's 30-second `Ping` keepalive frames with `Pong` (unresponsive connections are closed after 60 seconds).
4. **Recover cleanly from lag or disconnects**: If `{"type": "events_lagged", "skipped": N}` arrives (slow consumer during a high-volume burst), re-fetch `GET /api/v1/zones`, the active queue, and any open library page. On Wi-Fi drops or device sleep/resume, reconnect with bounded exponential backoff (e.g., `1s -> 2s -> 4s -> 8s -> max 15s`) and re-fetch state so missed events never leave stale UI state.

---

## 3. What to Watch Out For

### Handle HTTP `422 Unprocessable Entity` Gracefully
Resonance Core refuses to silently resample, truncate bit depth, or apply unrequested software attenuation. When a target renderer cannot reproduce a track natively, playback endpoints return HTTP `422` with `{"code": "bit_perfect_blocked", "error": "..."}` (and emit a `bit_perfect_blocked` WebSocket event). Match on `code` and show `error` in a non-fatal notice explaining the hardware or protocol constraint rather than treating it as a server crash.

### Drive Volume & Mute Strictly From Zone Capabilities
Always inspect `zone.capabilities.supports_hardware_volume`, `zone.state.hardware_volume`, and `zone.state.muted` for the **currently selected zone**:
- When `supports_hardware_volume` is `false`, hide or disable volume/mute controls and display a **Fixed** indicator. Do not call `/volume` or `/mute` (both return `422`).
- When `supports_hardware_volume` is `true` — whether because the renderer supports hardware volume/mute or because a software-volume DSP plugin is active for that zone — expose a `0..=100` slider calling `POST /api/v1/zones/{id}/volume` and a mute toggle calling `POST /api/v1/zones/{id}/mute`.
- Re-evaluate this whenever the user switches zones or when plugins/per-zone DSP settings change, because one zone can have active volume control while another remains fixed output.

### Derive Signal Path Badges From Server State
Never hardcode a "Bit-Perfect" label. Read `zone.state.signal_path.verdict` (and `signal_path.stages`) to distinguish between bit-perfect pass-through, DSP-enhanced playback, downsampled output, and blocked playback, and render the stage list when the user inspects the Signal Path.

### Choose the Right Audio Stream Endpoint for Local Playback
- **`GET /stream/track/{id}.{ext}`**: Delivers exact unmodified file bytes with full `Range: bytes=start-end` (`206 Partial Content`) support for seeking. The optional extension suffix helps strict media frameworks identify containers automatically.
- **`GET /stream/track/{id}/lossless.wav`** *(optional `?start_ms=<ms>`)*: Unpacks lossless containers (such as ALAC or FLAC) into uncompressed linear PCM WAV at identical native sample rate, bit depth, and channels when the client platform lacks a decoder for the source container; optional `start_ms` begins decoding at a millisecond offset.
- **`GET /stream/track/{id}/dsp.wav?zone_id=...`** *(optional `&start_ms=<ms>`)*: Applies any active server-side DSP chain for that zone. Only use this when the user has opted into DSP for that output.
- If your platform supports bypassing the OS mixer (such as direct ALSA `hw:X,Y`, CoreAudio hog mode, WASAPI exclusive, or USB audio drivers), consider offering an exclusive-output option for local DAC playback — or implement the Bridge HTTP + RASP protocol so Resonance Core can drive the device as a synchronized zone.

### Interpolate Playback Position Locally
Do not poll `GET /api/v1/zones/{id}` rapidly to animate progress bars or synchronized lyrics. Record `(position_ms, local_monotonic_now)` whenever `track_position_changed` or `zone_state_changed` arrives, interpolate locally while `status == "playing"` (clamped to `duration_ms`), and pause interpolation immediately on `paused` or `stopped`.

### Be Conservative With Artwork, Pagination & Meters
- **Artwork**: `album.artwork_id` and `track.artwork_id` are content-addressed hashes served with `Cache-Control: public, max-age=86400`. Cache decoded images by `artwork_id` in memory and/or on disk.
- **Large libraries**: Use `limit` and `offset` pagination on `/api/v1/tracks` and FTS search (`/api/v1/search?q=...`) instead of loading tens of thousands of rows unconditionally.
- **VU meters & visualizers**: `GET /api/v1/zones/{id}/meters` is intentionally pull-based rather than broadcast over WebSocket. Only poll it (around 8–16 Hz) when a visualizer is visible in the foreground *and* `status == "playing"`, and stop polling when backgrounded or screen-locked.

### Handle Metadata Enrichment & Optional Features Defensively
- Fetch `GET /api/v1/tracks/{id}/now-playing` when the active track changes. Lyrics, artist bios, and album notes may be absent on first play or delayed if upstream metadata providers (LRCLIB / MusicBrainz) rate-limit requests; treat missing fields as normal optional UI states.
- Grouped zones (`zone.kind == "grouped_renderers"`) use the exact same `/api/v1/zones/{id}/*` transport and queue routes as single zones, with per-member sync telemetry under `zone.group`. Only same-protocol hardware-synchronized zones can be grouped (**RASP** + **RASP**, or **Sonos** + **Sonos** native hardware bonding; cross-protocol and solo-only protocols return `400 Bad Request`).
- Plugins and per-zone DSP (`/api/v1/plugins`, `/api/v1/zones/{id}/dsp`) are optional; simple remote-control clients do not need to implement plugin management unless desired.

---

## 4. Generating Typed Client SDKs From OpenAPI

Both [`openapi.yaml`](./openapi.yaml) and [`bridge-openapi.yaml`](./bridge-openapi.yaml) are **OpenAPI 3.1.0** specifications kept continuously verified against the server routes and DTOs by contract tests. You can generate strongly typed clients in most languages:

```bash
# TypeScript / Fetch
openapi-generator-cli generate -i docs/api/openapi.yaml -g typescript-fetch -o generated/ts-client

# Kotlin
openapi-generator-cli generate -i docs/api/openapi.yaml -g kotlin -o generated/kotlin-client

# Swift
openapi-generator-cli generate -i docs/api/openapi.yaml -g swift5 -o generated/swift-client

# C++ / Qt
openapi-generator-cli generate -i docs/api/openapi.yaml -g cpp-qt-client -o generated/qt-client

# Python
openapi-generator-cli generate -i docs/api/openapi.yaml -g python -o generated/py-client
```

### Official Rust SDK (`resonance-client` & `resonance-core`)

For Rust clients, depend directly on [`resonance-client`](../../crates/resonance-client) and [`resonance-core`](../../crates/resonance-core):

- **Authentication & typed errors**: Construct with `ResonanceClient::new(url)`, `with_auth_token(url, token)`, or `try_with_auth_token(url, token)` (validates HTTP header characters). All path segments are percent-encoded and server `ErrorResponse` payloads map cleanly into typed `ResonanceError` variants.
- **Bounded response & timeout defaults**: Enforces `16 MiB` JSON, `32 MiB` artwork, `512 MiB` buffered audio, and `64 KiB` error-body caps with `5s` connect / `30s` standard / `1800s` long-operation timeouts.
- **Progressive local audio streaming**: Use `open_raw_track_stream`, `open_lossless_wav_stream`, and `open_dsp_wav_stream` (returning a streaming `HttpStreamResponse`) alongside `raw_stream_url` / `lossless_wav_stream_url` / `dsp_wav_stream_url` so local playback begins immediately without buffering full hi-res files in RAM.
- **Resilient WebSocket listener**: `spawn_event_listener()` and `spawn_event_listener_with_status()` (returning `(mpsc::Receiver<ServerEvent>, Arc<AtomicBool>)`) handle `http`→`ws`/`https`→`wss` upgrades, Bearer auth, automatic 2-second reconnect, Ping→Pong keepalive, bounded 256-event queuing, and `ServerEvent::EventsLagged` synthesis. Clients can read the live `AtomicBool` to back off fallback HTTP polling while WebSocket push is healthy.
- **Collaborative Rooms companion client**: `RoomsCompanionClient` (re-exported from `resonance-client`) talks to `resonance-rooms` (`http://127.0.0.1:8767`, optional Bearer auth, 600 ms connect / 12 s request timeout) with strongly typed DTOs (`RoomsDaemonStatus`, `CollaborativeRoomSummary`, `CollaborativeRoomDetail`, etc.).
