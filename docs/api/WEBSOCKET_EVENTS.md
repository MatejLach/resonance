# Resonance Real-Time WebSocket Events Reference

Connect any third-party client to the Resonance Core event stream to receive instant push updates for playback state, track position, queue edits, device discovery, library scans, NAS mounts, zone groups, playlists, plugins, and bit-perfect blocks — with zero polling required for core state.

- **API Version**: `v1` (`1.0.0`)
- **Endpoint**: `ws://<server-ip>:8765/api/v1/events` (pass `Authorization: Bearer <token>` or `?token=<token>` when `server.auth_token` is configured)
- **Framing**: UTF-8 JSON text frames (`Message::Text`)
- **Discriminator**: Internally tagged on `"type"` (`snake_case`)
- **Keepalive**: Server sends WebSocket `Ping` frames every **30 seconds** and closes unresponsive connections after **60 seconds** without a `Pong` or client frame. Client-initiated `Ping` frames are answered immediately with a matching `Pong`.
- **Lag Notification**: Slow consumers that fall behind the server's broadcast buffer receive an `events_lagged` event reporting how many events were skipped instead of silent drops.

---

## 1. Recommended Client Lifecycle

1. **Bootstrap via REST**: On connect (or reconnect), fetch initial state with `GET /api/v1/zones`, `GET /api/v1/zones/{active_id}/queue`, and `GET /api/v1/devices` (remember that collection endpoints return paginated envelopes `{ items, total, limit, offset, has_more }`).
2. **Open WebSocket**: Connect to `ws://<host>:8765/api/v1/events` and make sure your WebSocket client replies to server `Ping` frames with `Pong` (most libraries do this automatically once the read/write halves remain open).
3. **Apply Incremental Events**: Update local models whenever `zone_state_changed`, `track_position_changed`, `zone_queue_changed`, etc. arrive.
4. **Resync on `events_lagged`**: If `{"type": "events_lagged", "skipped": N}` arrives, at least `N` events were dropped because the client fell behind a burst (such as a large library scan). Re-fetch `GET /api/v1/zones`, the active queue, and any visible library page so UI state stays exact.
5. **Smooth Progress Interpolation**: Between `track_position_changed` events (emitted roughly once per second while `status == "playing"`), interpolate the progress bar and synchronized lyrics locally using a monotonic clock (`position_ms + elapsed_since_last_sync_ms`), clamped to `duration_ms`. Snap immediately whenever a new `track_position_changed` or `zone_state_changed` arrives.
6. **Exponential Backoff on Disconnect**: On mobile networks or after device sleep/resume, reconnect with bounded backoff (`1s → 2s → 4s → 8s → max 15s`) and re-fetch `GET /api/v1/zones` after reconnecting so no missed events leave stale UI state.
7. **Live VU Meters (Optional)**: High-frequency PCM meters are intentionally *not* pushed over WebSocket to preserve battery and Wi-Fi bandwidth on phones. Poll `GET /api/v1/zones/{id}/meters` at 8–16 Hz **only** while the Now Playing screen is active and `status == "playing"`.

---

## 2. Complete Event Catalog (All 28 `ServerEvent` Variants)

### Playback, Queue & Bit-Perfect Events

#### `zone_state_changed`
Emitted whenever playback starts, pauses, resumes, stops, changes track, updates volume/mute/repeat/shuffle/autoplay, or finishes a track.

```json
{
  "type": "zone_state_changed",
  "zone_id": "alsa:hw:1,0",
  "state": {
    "status": "playing",
    "current_track": {
      "id": "trk-001",
      "album_id": "alb-001",
      "album_title": "Kind of Blue",
      "artist_id": "art-001",
      "artist_name": "Miles Davis",
      "title": "So What",
      "track_number": 1,
      "disc_number": 1,
      "duration_ms": 562000,
      "composer": "Miles Davis",
      "genre": "Jazz",
      "year": 1959,
      "codec": "flac",
      "sample_rate": 96000,
      "bit_depth": 24,
      "channels": 2,
      "file_path": "/srv/music/Miles Davis/Kind of Blue/01 So What.flac",
      "file_size_bytes": 184231040,
      "artwork_id": "art-hash-123",
      "created_at": 1766700000
    },
    "current_queue_index": 0,
    "position_ms": 0,
    "duration_ms": 562000,
    "hardware_volume": null,
    "muted": false,
    "repeat_mode": "off",
    "shuffle": false,
    "autoplay": false,
    "signal_path": {
      "verdict": { "kind": "verified_bit_perfect" },
      "source_format": { "codec": "flac", "sample_rate": 96000, "bit_depth": 24, "channels": 2 },
      "output_format": { "codec": "flac", "sample_rate": 96000, "bit_depth": 24, "channels": 2 },
      "exclusive_mode": true,
      "software_volume_bypassed": true,
      "hardware_clock_rate_hz": 96000,
      "stages": [
        { "name": "Source", "detail": "FLAC 24-bit / 96 kHz", "status": "bit_perfect" },
        { "name": "Output", "detail": "ALSA Direct Hardware (hw:1,0)", "status": "hardware_exclusive" }
      ]
    },
    "last_error": null
  }
}
```

#### `zone_queue_changed`
Emitted when a zone's queue is replaced, appended to (including Autoplay continuation batches), cleared, or its active track index advances. Auto-queued entries set `"auto_queued": true` and may include an `"auto_reason"` string explaining the acoustic or Discover signal.

```json
{
  "type": "zone_queue_changed",
  "zone_id": "alsa:hw:1,0",
  "items": [
    {
      "id": "qi-1",
      "track": { "...": "Track object" },
      "added_at": 1766700000,
      "auto_queued": false
    }
  ],
  "current_index": 0
}
```

#### `track_position_changed`
Lightweight periodic tick emitted while a zone is playing or after a seek.

```json
{
  "type": "track_position_changed",
  "zone_id": "alsa:hw:1,0",
  "position_ms": 42150,
  "duration_ms": 562000
}
```

#### `signal_path_changed`
Emitted when the verified bit-perfect `SignalPath` is computed or updated for a zone.

```json
{
  "type": "signal_path_changed",
  "zone_id": "alsa:hw:1,0",
  "signal_path": {
    "verdict": { "kind": "verified_bit_perfect_unpacked" },
    "source_format": { "codec": "alac", "sample_rate": 96000, "bit_depth": 24, "channels": 2 },
    "output_format": { "codec": "wav", "sample_rate": 96000, "bit_depth": 24, "channels": 2 },
    "exclusive_mode": true,
    "software_volume_bypassed": true,
    "hardware_clock_rate_hz": 96000,
    "stages": []
  }
}
```

#### `bit_perfect_blocked`
Emitted whenever playback is refused because the target device cannot reproduce the track without resampling, bit truncation, or lossy transcoding.

```json
{
  "type": "bit_perfect_blocked",
  "zone_id": "plugin:org.resonance.renderer.airplay:airplay:192.168.1.43:5000",
  "track_id": "trk-001",
  "reason": "AirPlay 1 RAOP supports 16-bit / 44.1 kHz only; track is 24-bit / 96 kHz"
}
```

---

### Synchronized Zone Group Events

#### `zone_group_created`
```json
{
  "type": "zone_group_created",
  "zone": { "...": "Full Zone object with kind = 'grouped_renderers' and group telemetry" }
}
```

#### `zone_group_updated`
Emitted when members, name, offsets, or sync alignment telemetry change on a group.
```json
{
  "type": "zone_group_updated",
  "zone": { "...": "Updated grouped Zone object" }
}
```

#### `zone_group_disbanded`
```json
{
  "type": "zone_group_disbanded",
  "group_id": "group-a1b2c3d4e5"
}
```

---

### Device Discovery Events

#### `device_discovered`
```json
{
  "type": "device_discovered",
  "device": { "...": "DiscoveredDevice object" }
}
```

#### `device_updated`
```json
{
  "type": "device_updated",
  "device": { "...": "Updated DiscoveredDevice object" }
}
```

#### `device_lost`
```json
{
  "type": "device_lost",
  "device_id": "upnp-uuid:1234"
}
```

---

### Library Scan Events

#### `library_scan_started`
```json
{
  "type": "library_scan_started",
  "folders": ["/srv/music/flac", "/srv/music/alac"]
}
```

#### `library_scan_progress`
```json
{
  "type": "library_scan_progress",
  "scanned_files": 250,
  "current_path": "/srv/music/flac/Miles Davis/Kind of Blue/01 So What.flac"
}
```

#### `library_scan_completed`
Clients should refresh albums/artists/stats (`GET /api/v1/albums`, `GET /api/v1/stats`) upon receiving this event.

```json
{
  "type": "library_scan_completed",
  "report": {
    "scanned_files": 1420,
    "added_tracks": 12,
    "updated_tracks": 0,
    "removed_tracks": 0,
    "skipped_unchanged": 1408,
    "errors": [],
    "suppressed_errors": 0,
    "duration_ms": 845
  }
}
```

---

### NAS Storage Events

#### `network_share_mounted`
```json
{
  "type": "network_share_mounted",
  "share": { "...": "NetworkShare object (status.state = 'mounted')" }
}
```

#### `network_share_unmounted`
```json
{
  "type": "network_share_unmounted",
  "share_id": "share-uuid-123"
}
```

#### `network_share_error`
```json
{
  "type": "network_share_error",
  "share_id": "share-uuid-123",
  "error": "mount.cifs failed: permission denied"
}
```

---

### Isolated Plugin & Bit-Perfect Mode Events

#### `plugin_installed`
```json
{
  "type": "plugin_installed",
  "plugin": { "...": "PluginInfo object (secrets redacted)" }
}
```

#### `plugin_updated`
```json
{
  "type": "plugin_updated",
  "plugin": { "...": "Updated PluginInfo object (enable/disable/settings change)" }
}
```

#### `plugin_uninstalled`
```json
{
  "type": "plugin_uninstalled",
  "plugin_id": "org.resonance.dsp.software-volume"
}
```

#### `plugin_faulted`
Emitted when a sandboxed plugin traps (out-of-bounds memory, panic, fuel exhaustion, or runtime error). The core server isolates the fault and continues running without crashing.
```json
{
  "type": "plugin_faulted",
  "plugin_id": "org.example.faulty-dsp",
  "error": "res_dsp_process_f64 trapped: all fuel consumed by WebAssembly",
  "auto_disabled": true
}
```

#### `plugin_source_sync_updated`
Emitted when a `music_source` plugin catalog sync starts, makes progress, stops, completes, or fails.
```json
{
  "type": "plugin_source_sync_updated",
  "status": {
    "plugin_id": "org.resonance.source.subsonic",
    "plugin_name": "Subsonic / OpenSubsonic",
    "state": "running",
    "mode": "incremental",
    "pages_fetched": 3,
    "tracks_scanned": 48,
    "new_tracks": 12,
    "updated_tracks": 0,
    "skipped_tracks": 36,
    "removed_tracks": 0,
    "current_item": "Miles Davis — Kind of Blue",
    "started_at": 1766700000,
    "elapsed_ms": 1420
  }
}
```

#### `bit_perfect_mode_changed`
```json
{
  "type": "bit_perfect_mode_changed",
  "strict_bit_perfect_mode": true,
  "disabled_plugin_ids": ["org.resonance.dsp.software-volume"]
}
```

#### `zone_dsp_changed`
Emitted whenever a zone's per-zone DSP chain, filter order, A/B toggle, uploaded IR blob, or per-zone Bit-Perfect Mode changes.
```json
{
  "type": "zone_dsp_changed",
  "zone_id": "alsa:hw:1,0",
  "bit_perfect_mode": false,
  "active_stage_names": ["Living Room Convolution", "2x Linear-Phase SRC"]
}
```

### Playlist Events

#### `playlist_created`
Emitted when a server-side playlist is created or imported (from M3U8, Subsonic, or a music source plugin; plugin source playlist imports also emit `playlist_created` when appending via `playlist_id`).
```json
{
  "type": "playlist_created",
  "playlist": {
    "id": "pl-001",
    "name": "Late Night Mix",
    "description": "Local + Subsonic + Plex",
    "source": null,
    "external_id": null,
    "track_count": 12,
    "total_duration_ms": 3120000,
    "artwork_id": "art-hash-123",
    "created_at": 1766700000,
    "updated_at": 1766700000
  }
}
```

#### `playlist_updated`
Emitted when a playlist is renamed, its tracks are added/removed/reordered, or tracks are appended via M3U8 import (`playlist_id`).
```json
{
  "type": "playlist_updated",
  "playlist": { "...": "Updated Playlist summary object" }
}
```

#### `playlist_deleted`
Emitted when a server-side playlist is deleted.
```json
{
  "type": "playlist_deleted",
  "playlist_id": "pl-001"
}
```

### Stream Health & Lag Events

#### `events_lagged`
Emitted when a slow WebSocket client falls behind the server's in-memory broadcast buffer and one or more events had to be dropped. Clients should treat this as a signal to re-sync state via REST (`GET /api/v1/zones`, active queue, and visible library pages).
```json
{
  "type": "events_lagged",
  "skipped": 42
}
```

---

## 3. Quick Test From the Terminal

Using [`websocat`](https://github.com/vi/websocat) (or Python `websockets`):

```bash
websocat ws://127.0.0.1:8765/api/v1/events
```
