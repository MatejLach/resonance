# Resonance Core REST & Streaming API Reference

Resonance Core (`resonance-server` or the embedded server inside Resonance Desktop's All-in-One mode) exposes a clean, versioned **HTTP/JSON REST API** under `/api/v1/`, a **real-time WebSocket stream** at `/api/v1/events`, and **bit-perfect HTTP audio streaming** under `/stream/track/`.

- **Machine-readable OpenAPI 3.1 spec**: [`openapi.yaml`](./openapi.yaml) (also served live at `GET /api/v1/openapi.yaml`)
- **Resonance Bridge endpoint spec**: [`bridge-openapi.yaml`](./bridge-openapi.yaml) (also served live at `GET /api/v1/bridge-openapi.yaml`)
- **Real-time WebSocket events**: [`WEBSOCKET_EVENTS.md`](./WEBSOCKET_EVENTS.md)
- **Third-party client developer guide**: [`CLIENT_DEVELOPER_GUIDE.md`](./CLIENT_DEVELOPER_GUIDE.md)

---

## 1. Base Conventions

| Property | Value |
|---|---|
| Default Base URL | `http://<server-ip>:8765` |
| Content-Type | `application/json; charset=utf-8` (except artwork images, audio streams, and YAML specs) |
| Field Naming | `snake_case` everywhere |
| Timestamps | Unix epoch **seconds** (`i64`) unless suffixed `_ms` (**milliseconds**) |
| CORS / Origin | Same-origin and loopback origins allowed; cross-origin browser requests to control routes (including `/api/v1/artwork/{id}/palette`) return `403 Forbidden`. Audio streams (`/stream/*`) and raw artwork (`GET /api/v1/artwork/{id}`) remain reachable on the LAN for renderers. |
| Access & Auth | `/api/v1/*` (including `/api/v1/health`) defaults to loopback-only unless `server.enable_lan_api = true` is set in `config.toml`, and rejects cross-origin browser requests (`403 Forbidden`). When `server.auth_token` is configured, pass `Authorization: Bearer <token>` (or `?token=<token>` on WebSocket `/api/v1/events`); `/api/v1/health` is exempt from Bearer token verification, while `/stream/*` and raw `GET`/`HEAD /api/v1/artwork/{id}` bypass LAN/Origin/Bearer checks for network streamers. Bridge endpoints also support `Authorization: Bearer <token>`. |

### Pagination Convention

All primary collection endpoints (`GET /api/v1/albums`, `/artists`, `/tracks`, `/playlists`, `/zones`, `/devices`) accept optional `limit` and `offset` query parameters and return a consistent paginated JSON envelope along with an `X-Total-Count` HTTP response header:

```bash
curl -i "http://192.168.1.10:8765/api/v1/albums?limit=50&offset=100"
```

```http
HTTP/1.1 200 OK
x-total-count: 1240
content-type: application/json
```

```json
{
  "items": [ ... ],
  "total": 1240,
  "limit": 50,
  "offset": 100,
  "has_more": true
}
```

- `limit` is clamped to `1..=2000` (`1..=5000` for `/api/v1/tracks`); `offset` is clamped to `>= 0`.
- Advance through large libraries by incrementing `offset += limit` while `has_more` is `true`.

### Standard Error Response & HTTP Status Codes

Every JSON API error returns an envelope with a machine-readable `code` and human-readable `error` string (binary image endpoints `GET /api/v1/artwork/{id}` and `GET /api/v1/plugin-media/{id}` return an empty `404 Not Found` body when missing):

```json
{
  "code": "bit_perfect_blocked",
  "error": "bit-perfect playback blocked: device does not support 192000 Hz natively"
}
```

| HTTP Status | Meaning | When it occurs |
|---|---|---|
| `200 OK` | Success with JSON / binary payload | Queries, mutations returning data, full audio streams, JSON-returning deletes (`DELETE /api/v1/folders/delete`, `/zones/{id}/dsp/instances/{instance_id}`, `/playlists/{id}/tracks/{item_id}`) |
| `201 Created` | Resource created | `POST /api/v1/playlists`, `/playlists/import/m3u`, `/plugins/{id}/source/playlists/import`, `/discover/save-playlist`, `/zones/groups`, `/plugins/install`, `/plugins/reference/{id}`, `/zones/{id}/dsp/instances` |
| `204 No Content` | Success with empty body | Transport commands (`pause`, `resume`, `stop`, `seek`, `volume`, `mute`, `repeat`, `shuffle`) and empty-body deletes (`DELETE /api/v1/shares/{id}`, `/zones/{id}/queue`, `/zones/groups/{id}`, `/playlists/{id}`, `/plugins/{id}`, `/plugins/{id}/metadata/cache`) |
| `206 Partial Content` | Byte-range audio slice | `GET /stream/track/{id}.{ext}` with `Range: bytes=start-end` |
| `400 Bad Request` | Invalid input / group or plugin validation error | Malformed URI, empty name/track list, `< 2` members, cross-protocol or unsupported-protocol zone group, non-zero offset on a native Sonos group, custom share `mount_point`, or plugin error (`code: "plugin_error"`) |
| `401 Unauthorized` | Missing or invalid bearer token | `server.auth_token` is configured and request lacks a valid `Authorization: Bearer <token>` (response includes `WWW-Authenticate: Bearer`) |
| `403 Forbidden` | LAN API disabled or cross-origin blocked | Remote client called `/api/v1/*` while `server.enable_lan_api = false`, or cross-origin browser request |
| `404 Not Found` | Unknown ID | Track, album, artist, zone, device, share, or artwork not found |
| `413 Payload Too Large` | Request body limit exceeded | Standard JSON routes allow up to `2 MiB`; `/api/v1/plugins/install`, `/api/v1/plugins/{id}/blobs/{key}`, and `/api/v1/zones/{id}/dsp/instances/{instance_id}/blobs/{key}` allow up to `24 MiB` |
| `416 Range Not Satisfiable` | Unsatisfiable `Range` header | `GET /stream/track/{id}.{ext}` requested a byte range outside the file length (`Content-Range: bytes */<total>`) |
| `422 Unprocessable Entity` | **Bit-Perfect Policy Blocked** | Target DAC/streamer cannot play native sample rate/bit depth, software volume was requested on a fixed-volume DAC, or an upstream source attempted to transcode |
| `502 Bad Gateway` | Upstream network failure | Unreachable music source plugin server, NAS host, or network renderer |
| `500 Internal Server Error` | Unexpected server/protocol/audio/IO/DB error | Local disk/DB error, `protocol_error`, `unsupported_format`, `audio_hardware_error`, `audio_decode_error`, or `config_error` |

> **Client UX Tip:** Branch on `body.code == "bit_perfect_blocked"` (HTTP `422 Unprocessable Entity`) and surface `body.error` cleanly in a toast/banner — it explains *why* Resonance refused to degrade audio quality (for example, *"AirPlay 1 natively supports 16-bit / 44.1 kHz only"*).

---

## 2. System & Schema Discovery

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/v1/health` | Health probe (`status`, `version`, `api_version`, `plugin_abi_version`, `bit_perfect_enforced`, `lan_api_enabled`); exempt from Bearer auth checks |
| `GET` | `/api/v1/stats` | Library totals (`total_tracks`, `total_albums`, `total_artists`, `lossless_tracks`, `hi_res_tracks`, `total_duration_ms`, `music_folders`) |
| `GET` | `/api/v1/openapi.yaml` | Live OpenAPI 3.1 YAML spec for Resonance Core |
| `GET` | `/api/v1/openapi.json` | Live OpenAPI 3.1 JSON spec for Resonance Core |
| `GET` | `/api/v1/bridge-openapi.yaml` | Live OpenAPI 3.1 YAML spec for Resonance Bridge endpoints |
| `GET` | `/api/v1/bridge-openapi.json` | Live OpenAPI 3.1 JSON spec for Resonance Bridge endpoints |
| `POST` | `/api/v1/system/factory-reset` | Reset server state, plugins, shares, and database to factory defaults (`{"confirm": true}`; never modifies user music files) |

```bash
curl -s http://192.168.1.10:8765/api/v1/health
```
```json
{
  "status": "ok",
  "version": "0.1.0",
  "api_version": 1,
  "plugin_abi_version": 1,
  "bit_perfect_enforced": true,
  "lan_api_enabled": false
}
```

---

## 3. Library Browsing, Focus Filters & Search

| Method | Path | Query Parameters | Response |
|---|---|---|---|
| `GET` | `/api/v1/albums` | `codec`, `min_sample_rate`, `min_bit_depth`, `genre`, `lossless_only`, `q`, `limit` (default `200`, max `2000`), `offset` (default `0`) | `AlbumPage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `GET` | `/api/v1/albums/recent` | `limit` (default `12`, max `100`) | `Album[]` (most recently played first) |
| `GET` | `/api/v1/albums/{id}` | — | `AlbumDetail` (`{ album, tracks }`) |
| `GET` | `/api/v1/artists` | `limit` (default `200`, max `2000`), `offset` (default `0`) | `ArtistPage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `GET` | `/api/v1/artists/{id}` | — | `ArtistDetail` (`{ artist, albums }`) |
| `GET` | `/api/v1/artists/{id}/photo` | — | `ArtistPhotoResponse` (`{ artist_id, photo_media_id, artwork_id }`) |
| `GET` | `/api/v1/tracks` | `limit` (default `500`, max `5000`), `offset` (default `0`) | `TrackPage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `GET` | `/api/v1/tracks/{id}` | — | `Track` |
| `POST` | `/api/v1/tracks/{id}/played` | — | `{ "ok": true }` |
| `GET` | `/api/v1/search` | `q` (required, FTS5 full-text search) | `SearchResults` (`{ query, artists, albums, tracks }`) |

### Focus Filter Examples

```bash
# Hi-Res 24-bit+ lossless FLAC albums only
curl -s "http://192.168.1.10:8765/api/v1/albums?codec=flac&min_bit_depth=24&lossless_only=true"

# Instant full-text search across artists, albums, tracks, and composers
curl -s "http://192.168.1.10:8765/api/v1/search?q=Kind+of+Blue"
```

### Supported `AudioCodec` Values

`flac`, `alac`, `wav`, `aiff`, `dsd`, `wav_pack` (query parameter also accepts `wavpack`) (lossless), plus `mp3`, `aac`, `ogg_vorbis`, `opus`, `unknown`.

---

## 4. Artwork, Dynamic Palettes, Now Playing & Lyrics

| Method | Path | Response | Notes |
|---|---|---|---|
| `GET` | `/api/v1/artwork/{id}` | Raw image bytes | `Content-Type: image/jpeg` (or `png`/`webp`/`gif`), `Cache-Control: public, max-age=86400`, `X-Content-Type-Options: nosniff`; exempt from LAN API & Bearer auth so renderers can fetch album art directly |
| `GET` | `/api/v1/artwork/{id}/palette` | `ArtworkPalette` | 24-bit packed `0xRRGGBB` integers derived from album art (requires LAN API & Bearer auth like other control routes) |
| `GET` | `/api/v1/plugin-media/{id}` | Raw image bytes | Sanitized, re-encoded JPEG/PNG from the isolated plugin media cache (`Cache-Control: public, max-age=86400`, `X-Content-Type-Options: nosniff`, `CSP: default-src 'none'; sandbox`; requires LAN API & Bearer auth) |
| `GET` | `/api/v1/tracks/{id}/lyrics` | `TrackLyricsResponse` | Lyrics across local files, LRCLIB, and enabled `metadata_provider` plugins. Supports `?provider=<id>` and `?refresh=true` |
| `GET` | `/api/v1/tracks/{id}/now-playing` | `NowPlayingMetadata` | One-shot Now Playing payload: synced lyrics, provider list, palette, artist bio, album notes, plugin editorial sections, sanitized gallery photos, similar artists, record label / catalog number / release date, album tracklist, and other albums. Supports `?lyrics_provider=<id>&refresh=true` |
| `GET` | `/api/v1/tracks/{id}/enrichment` | `TrackEnrichmentRecord \| null` | Cached LRCLIB + MusicBrainz record stored in SQLite |

### Example: `GET /api/v1/tracks/{id}/lyrics?provider=lrclib`

```json
{
  "track_id": "trk-001",
  "lyrics": {
    "track_id": "trk-001",
    "synced": true,
    "source": "lrclib",
    "lines": [
      { "time_ms": 12450, "text": "Opening line of the song" },
      { "time_ms": 18900, "text": "Second synchronized lyric line" }
    ]
  },
  "providers": [
    {
      "provider_id": "lrclib",
      "provider_name": "LRCLIB",
      "synced": true,
      "lines": [
        { "time_ms": 12450, "text": "Opening line of the song" }
      ],
      "attribution": "LRCLIB",
      "source_url": "https://lrclib.net"
    }
  ],
  "available_providers": [
    {
      "id": "lrclib",
      "name": "LRCLIB",
      "kind": "builtin",
      "enabled": true,
      "has_lyrics": true,
      "synced": true
    }
  ]
}
```

### Example: `GET /api/v1/tracks/{id}/now-playing`

```json
{
  "track_id": "trk-001",
  "lyrics": {
    "track_id": "trk-001",
    "synced": true,
    "source": "lrclib",
    "lines": [
      { "time_ms": 12450, "text": "Opening line of the song" },
      { "time_ms": 18900, "text": "Second synchronized lyric line" }
    ]
  },
  "palette": {
    "dominant_hex": 2443370,
    "accent_hex": 12616956,
    "secondary_hex": 3718648,
    "background_top_hex": 1905459,
    "background_bottom_hex": 723986,
    "surface_hex": 1512486,
    "glow_hex": 8141549
  },
  "album_notes": "Recorded at 30th Street Studio, New York.",
  "artist_bio": "...",
  "similar_artists": ["John Coltrane", "Bill Evans"],
  "other_albums_by_artist": [],
  "album_tracks": [],
  "record_label": "Columbia",
  "catalog_number": "CS 8163",
  "release_date": "1959-08-17",
  "lyrics_providers": [
    { "id": "lrclib", "name": "LRCLIB", "kind": "builtin", "enabled": true, "has_lyrics": true, "synced": true }
  ],
  "editorial_sections": [
    {
      "provider_id": "org.resonance.metadata.wikipedia",
      "provider_name": "Wikipedia",
      "title": "History",
      "body": "Recorded in 1959 in New York City...",
      "source_url": "https://en.wikipedia.org/wiki/Kind_of_Blue",
      "attribution": "Wikipedia · CC BY-SA 4.0"
    }
  ],
  "artist_gallery": [
    {
      "media_id": "0123456789abcdef01234567",
      "provider_id": "org.resonance.metadata.wikipedia",
      "provider_name": "Wikimedia Commons",
      "caption": "Miles Davis performing live",
      "attribution": "Tom Palumbo",
      "license": "CC BY-SA 2.0",
      "width": 1200,
      "height": 800
    }
  ]
}
```

> **Decoding `ArtworkPalette` colors:** Each `*_hex` field is an unsigned 24-bit `0xRRGGBB` integer:
> - `r = (hex >> 16) & 0xFF`
> - `g = (hex >> 8) & 0xFF`
> - `b = hex & 0xFF`
>
> **Active lyric line calculation:** When `lyrics.synced == true`, iterate `lyrics.lines` and pick the last line whose `time_ms <= current_position_ms`. Tapping a lyric line can seek directly with `POST /api/v1/zones/{zone_id}/seek` using `{"position_ms": line.time_ms}`.

---

## 5. Metadata Enrichment Settings (LRCLIB + MusicBrainz)

Both online providers (`enable_lrclib_lyrics` and `enable_musicbrainz`) are **opt-in** (`false` by default) so Resonance makes no outbound enrichment requests until enabled. Audio files on disk are also never modified by default (`write_enriched_metadata_to_files: false`). All fetched lyrics and MusicBrainz metadata are cached in SQLite so each track, album, and artist is never fetched twice.

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/settings/metadata` | — | `MetadataConfig` |
| `POST` | `/api/v1/settings/metadata` | `MetadataConfig` | `MetadataConfig` |
| `POST` | `/api/v1/metadata/enrich` | `{"force": false, "track_ids": []}` | `EnrichmentReport` |
| `GET` | `/api/v1/metadata/status` | — | `EnrichmentStatus` (progress + friendly rate-limit cooldowns) |

### In-Library Discovery & Local Audio Feature Analysis

| Method | Path | Body / Query | Response |
|---|---|---|---|
| `GET` | `/api/v1/discover` | `?lens=&limit=&seed=&seed_track_id=&refresh=` (`lens` defaults to `hidden_gems`, `limit` defaults to `20` clamped `5..=60`; `refresh=true` bypasses both the 60s in-library overview cache and 15m plugin shelves cache) | `DiscoverOverview` |
| `POST` | `/api/v1/discover/feedback` | `DiscoverFeedbackRequest` (`snooze_days` optional, default `30`, clamped `1..=365`) | `TrackListeningStats` |
| `POST` | `/api/v1/discover/save-playlist` | `SaveDiscoverPlaylistRequest` | `201 Created` `PlaylistDetail` |
| `GET` | `/api/v1/settings/discover` | — | `DiscoverConfig` |
| `POST` | `/api/v1/settings/discover` | `DiscoverConfig` | `DiscoverConfig` |
| `POST` | `/api/v1/discover/analyze-audio` | Optional `AnalyzeAudioPayload` | `AudioAnalysisReport` |
| `GET` | `/api/v1/discover/analyze-audio/status` | — | `AudioAnalysisStatus` |
| `POST` | `/api/v1/discover/autoplay-recommendations` | Optional `AutoplayRecommendationsRequest` | `AutoplayRecommendationsResponse` (blended acoustic similarity + Discover feed picks with unique artists) |

---

## 6. Music Folders & NAS Shares

### Local Music Folders

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/folders` | — | `string[]` |
| `POST` | `/api/v1/folders` | `{"path": "/srv/music", "background": true}` | `ScanReport` (starts in background by default; poll `/api/v1/scan/status`, or pass `"background": false` to wait) |
| `POST` | `/api/v1/folders/remove` | `{"path": "/srv/music"}` | `string[]` (remaining folders) |
| `DELETE` | `/api/v1/folders/delete` | `{"path": "/srv/music"}` | `string[]` (DELETE alias) |
| `POST` | `/api/v1/scan` | Optional `{"full": false, "background": true}` | `ScanReport` (starts in background by default; poll `/api/v1/scan/status`, or pass `"background": false` to wait) |
| `GET` | `/api/v1/scan/status` | — | `LibraryScanStatus` |
| `POST` | `/api/v1/scan/stop` | — | `LibraryScanStatus` |

### NAS Shares (SMB/CIFS & NFS — Guest or Authenticated)

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/shares` | — | `NetworkShare[]` (passwords never returned) |
| `POST` | `/api/v1/shares` | `CreateNetworkShareRequest` (omit `mount_point`; non-empty custom paths return `400`) | `{ share, scan_report }` |
| `DELETE` | `/api/v1/shares/{id}` | — | `204 No Content` |
| `POST` | `/api/v1/shares/{id}/mount` | — | `{ share, scan_report }` |
| `POST` | `/api/v1/shares/{id}/unmount` | — | `NetworkShare` |
| `POST` | `/api/v1/shares/{id}/verify` | — | `ShareTestResult` |
| `POST` | `/api/v1/shares/{id}/scan` | Optional `{"full": false}` (always synchronous; `background` is ignored) | `ScanReport` |

---

## 7. Devices & Multi-Protocol Discovery

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/devices` | Query: `limit`, `offset` | `DevicePage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `POST` | `/api/v1/devices/discover` | — | `DiscoveredDevice[]` (refreshes local DACs + 3s SSDP/mDNS sweep) |
| `POST` | `/api/v1/devices/manual` | `{"description_url": "..."}` | `DiscoveredDevice` |

### Supported Manual Device URIs (`POST /api/v1/devices/manual`)

| Protocol | `description_url` Format | Example |
|---|---|---|
| UPnP AV / OpenHome *(or Bridge HTTP fallback)* | `http://<host>:<port>/<desc>.xml` (or `http://<host>:<port>`) | `http://192.168.1.40:49152/description.xml` |
| MPD Direct | `mpd://[:password@]<host>[:6600]` | `mpd://192.168.1.44:6600` |
| Resonance Bridge (RASP) | `bridge://[token@]<host>[:8766]` | `bridge://secret@192.168.1.50:8766` |

*(Remote desktop clients also use `POST /api/v1/devices/manual` with `bridge://<token>@<client_ip>:<port>` to register an ephemeral embedded RASP bridge for their local DACs, creating zones with IDs `bridge:<bridge_id>:<sanitized_device_id>`. SlimProto / Squeezelite players connect automatically to Resonance's built-in TCP port `3483` and register themselves without needing manual discovery. Proprietary hardware protocols — Sonos, Google Cast / Chromecast, and AirPlay — are provided as standalone `.rplugin` Output Protocol plugins configured via `/api/v1/plugins`.)*

---

## 8. Zones, Playback Control, Queue & Live Meters

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/zones` | Query: `limit`, `offset` | `ZonePage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `GET` | `/api/v1/zones/{id}` | — | `Zone` |
| `GET` | `/api/v1/zones/{id}/meters` | — | `AudioMeterSnapshot` (stereo dBFS VU/peak, 24-band spectrum, 48-sample waveform) |
| `GET` | `/api/v1/zones/{id}/queue` | — | `QueueItem[]` |
| `POST` | `/api/v1/zones/{id}/queue` | `{"track_ids": [...], "play_next": false}` | `QueueItem[]` |
| `DELETE` | `/api/v1/zones/{id}/queue` | — | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/play` | `{"track_ids": [...], "start_index": 0}` | `SignalPath` (or `400` / `422`) |
| `POST` | `/api/v1/zones/{id}/play-album` | `{"album_id": "...", "start_index": 0}` | `SignalPath` (or `400` / `422`) |
| `POST` | `/api/v1/zones/{id}/jump` | `{"index": 2}` | `SignalPath` (or `422`) |
| `POST` | `/api/v1/zones/{id}/pause` | — | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/resume` | — | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/stop` | — | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/next` | — | `204 No Content` (or `422`) |
| `POST` | `/api/v1/zones/{id}/previous` | — | `204 No Content` (or `422`) |
| `POST` | `/api/v1/zones/{id}/seek` | `{"position_ms": 45000}` | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/volume` | `{"volume": 65}` (`0..=100`) | `204 No Content` (or `422` on Fixed Volume DACs) |
| `POST` | `/api/v1/zones/{id}/mute` | `{"muted": true}` | `204 No Content` (or `422`) |
| `POST` | `/api/v1/zones/{id}/repeat` | `{"mode": "off" \| "track" \| "queue"}` | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/shuffle` | `{"shuffle": true}` | `204 No Content` |
| `POST` | `/api/v1/zones/{id}/autoplay` | `{"autoplay": true}` | `204 No Content` (continues playback after queue finishes via acoustic + Discover blend) |

### Volume, Mute & Fixed Output

Check `zone.capabilities.supports_hardware_volume`, `zone.state.hardware_volume`, and `zone.state.muted`:
- When `supports_hardware_volume == false`, the output is in **Fixed Output** mode (for example, a direct hardware DAC with no active volume plugin). Hide volume and mute controls and display a *"Fixed"* indicator instead of calling `/volume` or `/mute`.
- When `supports_hardware_volume == true` (either device hardware volume or an active software-volume DSP plugin on the zone), render a `0..=100` volume slider calling `POST /api/v1/zones/{id}/volume` and a mute toggle calling `POST /api/v1/zones/{id}/mute`.

---

## 9. Synchronized Multi-Zone Groups

| Method | Path | Body | Response |
|---|---|---|---|
| `POST` | `/api/v1/zones/groups` | `{"name": "Whole Home", "member_zone_ids": ["z1", "z2"], "member_offsets_ms": {"z2": -25}}` | `201 Created` `Zone` |
| `POST` | `/api/v1/zones/groups/{id}` | `{"name": ..., "member_zone_ids": ..., "member_offsets_ms": ...}` | `Zone` |
| `POST` | `/api/v1/zones/groups/{id}/members/{member_id}/offset` | `{"offset_ms": -30}` (`-5000..=5000`; non-zero values require RASP groups — `0` is a no-op on Sonos) | `Zone` |
| `POST` | `/api/v1/zones/groups/{id}/resync` | — | `Zone` |
| `DELETE` | `/api/v1/zones/groups/{id}` | — | `204 No Content` |

Grouping is strictly restricted to hardware-synchronized protocols where all members share the same sync domain:
- **RASP**: Local DACs (`local_alsa` / `local_core_audio` / `local_wasapi`), client-local DACs (embedded RASP bridge), standalone `resonance-bridge`, and the Volumio 4 plugin. Supports live per-member `sync_offset_ms` calibration.
- **Sonos Native**: Two or more Sonos speakers discovered via `org.resonance.renderer.sonos` (`"sonos-native-group"` / `"native-group-sync"` in `zone.capabilities.protocol_info`), coordinated via native `x-rincon:` hardware bonding. Manual non-zero offsets return `400 Bad Request`.
- Cross-protocol groups (e.g. RASP + Sonos) and solo-only protocols (OpenHome, UPnP/DLNA, MPD Direct, SlimProto, AirPlay 1, Google Cast) return `400 Bad Request`.

Once created, a grouped zone is controlled with the **exact same `/api/v1/zones/{id}/*` endpoints** as any single zone (`play`, `play-album`, `pause`, `resume`, `seek`, `queue`, etc.). Its live per-member drift and RTT telemetry appear under `zone.group`.

---

## 10. Bit-Perfect Audio Streaming (For Local Playback in Clients)

Third-party clients that want to play music directly on the user's phone, tablet, or laptop (device speakers, headphone jack, or USB DAC) can stream directly from Resonance Core:

| Method | Path | Description |
|---|---|---|
| `GET` | `/stream/track/{id}.{ext}` | Exact original unmodified file bytes (local, NAS, or `music_source` plugin). Full `Range: bytes=start-end` (`206 Partial Content`) support for instant seeking. |
| `GET` | `/stream/track/{id}/lossless.wav` | Bit-exact lossless container unpack into uncompressed linear PCM WAV at identical native sample rate, bit depth, and channels (zero resampling, zero DSP). Supports optional `?start_ms=<ms>` seek offset. |
| `GET` | `/stream/track/{id}/dsp.wav` | Uncompressed linear PCM WAV processed through any currently enabled DSP plugins (software volume, crossfeed, EQ, FIR convolution, variable-rate upsampling/SRC). Supports optional `?zone_id=<id>` and `?start_ms=<ms>`. Intentionally non-bit-perfect when DSP plugins are active. |

### Example

```bash
# Stream exact original FLAC bytes with HTTP Range support
curl -I http://192.168.1.10:8765/stream/track/trk-001.flac

# Or fetch unpacked bit-exact PCM WAV for players lacking ALAC/WavPack decoders
curl -I http://192.168.1.10:8765/stream/track/trk-001/lossless.wav
```

---

## 11. Resonance Bridge Protocol (Turn Any Device Into a Native Zone)

If your third-party client (or a companion daemon on a single-board computer, mini-PC, or mobile device) wants to appear as a **remotely controllable, multi-room-syncable zone** inside Resonance Core, implement the 4-endpoint `resonance-bridge` HTTP API documented in [`bridge-openapi.yaml`](./bridge-openapi.yaml) alongside **RASP (Resonance Audio Synchronization Protocol)** (`8766/udp` binary `RCLK` clock discipline + `8768/tcp` sample-indexed PCM & telemetry; full wire specification in [`RASP_PROTOCOL.md`](./RASP_PROTOCOL.md)) and advertise `_resonance-bridge._tcp.local.` over mDNS (default port `8766`) — or register ephemerally via `POST /api/v1/devices/manual` using `bridge://<token>@<client_ip>:<port>`. Resonance Core will automatically discover it, query its exact hardware capabilities, stream bit-perfect integer PCM to it for both solo and sub-millisecond grouped playback, and display its live acoustic-aligned VU meters.

---

## 12. Isolated Plugin Manager & Bit-Perfect Mode

Resonance supports isolated WebAssembly (`.rplugin`) plugins across six capability categories: **Audio DSP** (software volume, headphone crossfeed, EQ, convolution, upsampler), **Music Sources** (Subsonic/Navidrome, Jellyfin, Emby, Plex, etc.), **Renderer Protocols** (Sonos, AirPlay, Chromecast, etc.), **Metadata & Lyrics Providers** (Wikipedia, LRCLIB-style lyrics, bios), **Discover Providers** (Mastodon, curated shelves), and **Playback Observers** (Last.fm scrobbling, ListenBrainz). See [`docs/PLUGINS.md`](../PLUGINS.md) for the full ABI v1 developer guide and security model.

| Method | Path | Body / Query | Response |
|---|---|---|---|
| `GET` | `/api/v1/plugins` | — | `PluginManagerStatus` (`strict_bit_perfect_mode`, `signal_path_bit_perfect`, installed `plugins`) |
| `POST` | `/api/v1/plugins/install` | `{"file_path": "/path/to/foo.rplugin", "enable": false}` (loopback-only `.rplugin` path) or `{"filename": "foo.rplugin", "archive_base64": "...", "enable": false}` (up to 24 MiB body; required for remote clients). Note: `enable: true` on an `audio_dsp` plugin while `strict_bit_perfect_mode` is active installs it disabled (`enabled: false`, `201 Created`). | `201 Created` `PluginInfo` (or `413`) |
| `POST` | `/api/v1/plugins/reference/{id}` | — | `201 Created` `PluginInfo` (installs an official standalone `.rplugin` reference package) |
| `GET` | `/api/v1/plugins/{id}` | — | `PluginInfo` (secret settings redacted; keys listed in `configured_secrets`) |
| `DELETE` | `/api/v1/plugins/{id}` | — | `204 No Content` |
| `POST` | `/api/v1/plugins/{id}/enable` | `{"allow_non_bit_perfect": true}` (optional; required to enable DSP plugins while Bit-Perfect Mode is on) | `PluginInfo` |
| `POST` | `/api/v1/plugins/{id}/disable` | — | `PluginInfo` |
| `PUT` | `/api/v1/plugins/{id}/settings` | `{"settings": {"volume": 75}, "priority": 100}` | `PluginInfo` |
| `POST` | `/api/v1/plugins/{id}/blobs/{key}` | `{"filename": "room_48k.wav", "data_base64": "..."}` (up to 16 MiB decoded / 24 MiB HTTP body) | `PluginBlobInfo` (or `413`) |
| `POST` | `/api/v1/plugins/{id}/ui/evaluate` | `{"settings": {...}, "sample_rate": 48000}` (both optional) | `PluginUiEvaluateResponse` (curves, draggable handles, summary badges) |
| `POST` | `/api/v1/plugins/{id}/ui/action` | `{"action_id": "auto_headroom", "input_text": null}` | `PluginUiActionResponse` |
| `POST` | `/api/v1/plugins/{id}/source/verify` | — | `PluginSourceTestResult` |
| `GET` | `/api/v1/plugins/{id}/source/sync` | — | `PluginSourceSyncStatus` (live progress & last report) |
| `POST` | `/api/v1/plugins/{id}/source/sync` | `{"mode": "incremental"}` or `{"mode": "full"}` (optional; defaults to `"incremental"`) | `PluginSourceSyncReport` |
| `POST` | `/api/v1/plugins/{id}/source/sync/start` | `{"mode": "incremental"}` or `{"mode": "full"}` (optional; idempotent while running) | `PluginSourceSyncStatus` |
| `POST` | `/api/v1/plugins/{id}/source/sync/stop` | — | `PluginSourceSyncStatus` (cancels ongoing sync) |
| `GET` | `/api/v1/plugins/{id}/source/search` | `?q=...` | `PluginSourceSearchResult` |
| `POST` | `/api/v1/plugins/{id}/renderer/discover` | — | `DiscoveredDevice[]` |
| `POST` | `/api/v1/plugins/{id}/metadata/verify` | — | `PluginSourceTestResult` |
| `DELETE` | `/api/v1/plugins/{id}/metadata/cache` | — | `204 No Content` (purges isolated plugin metadata, discover & image cache) |
| `POST` | `/api/v1/plugins/{id}/discover/verify` | — | `PluginSourceTestResult` |
| `POST` | `/api/v1/plugins/{id}/observer/verify` | — | `PluginSourceTestResult` |
| `POST` | `/api/v1/playback/bit-perfect-mode` | `{"enabled": true}` (global restore: disables all signal-modifying plugins and turns on Bit-Perfect Mode across every zone) | `BitPerfectModeResponse` |

### Per-Zone DSP Chains, Impulse Response Uploads & Declarative UI Evaluation

Each playback zone can maintain its own ordered chain of DSP filter instances (including multiple instances of the same plugin with independent labels, A/B bypass toggles, settings, uploaded binary blobs, and interactive curve/action callbacks) while other zones remain bit-perfect.

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/zones/{id}/dsp` | — | `ZoneDspChainStatus` (zone `bit_perfect_mode`, ordered `instances`, live `telemetry`) |
| `POST` | `/api/v1/zones/{id}/dsp/bit-perfect` | `{"enabled": true}` | `ZoneDspChainStatus` (toggles Bit-Perfect Mode for this zone only) |
| `POST` | `/api/v1/zones/{id}/dsp/instances` | `{"plugin_id": "...", "label": "Room IR", "enabled": true, "settings": {}, "allow_non_bit_perfect": true}` | `201 Created` `ZoneDspChainStatus` |
| `PUT` | `/api/v1/zones/{id}/dsp/instances/{instance_id}` | `{"label": "...", "enabled": false, "settings": {...}, "allow_non_bit_perfect": true}` | `ZoneDspChainStatus` |
| `DELETE` | `/api/v1/zones/{id}/dsp/instances/{instance_id}` | — | `ZoneDspChainStatus` |
| `POST` | `/api/v1/zones/{id}/dsp/reorder` | `{"instance_ids": ["dsp-2", "dsp-1"]}` | `ZoneDspChainStatus` |
| `POST` | `/api/v1/zones/{id}/dsp/instances/{instance_id}/blobs/{key}` | `{"filename": "living_room_48k.wav", "data_base64": "..."}` | `PluginBlobInfo` (or `413`) |
| `POST` | `/api/v1/zones/{id}/dsp/instances/{instance_id}/ui/evaluate` | `{"settings": {...}, "sample_rate": 48000}` | `PluginUiEvaluateResponse` (interactive GPU curve plots & handles) |
| `POST` | `/api/v1/zones/{id}/dsp/instances/{instance_id}/ui/action` | `{"action_id": "import_autoeq", "input_text": "Preamp: -5.4 dB\nFilter 1: ..."}` | `PluginUiActionResponse` |

Pass `?zone_id=<zone_id>` to `GET /stream/track/{id}/dsp.wav` to stream a track processed through that specific zone's independent DSP chain (including variable output sample rate / channel count from SRC or Procedural EQ plugins).

---

## 13. Server-Side Mixed-Source Playlists, M3U8 & Third-Party Imports

Playlists are stored server-side in SQLite so every connected client sees the same playlists in real time. A single playlist can freely mix tracks from local folders, NAS shares, and music source plugins (Subsonic, Plex, Jellyfin, Emby, etc.).

| Method | Path | Body | Response |
|---|---|---|---|
| `GET` | `/api/v1/playlists` | Query: `limit`, `offset` | `PlaylistPage` (`{ items, total, limit, offset, has_more }`) + `X-Total-Count` |
| `POST` | `/api/v1/playlists` | `{"name": "Evening Jazz", "description": "...", "track_ids": [...]}` | `201 Created` `Playlist` |
| `GET` | `/api/v1/playlists/{id}` | — | `PlaylistDetail` (`playlist` + ordered `items[]`) |
| `PUT` | `/api/v1/playlists/{id}` | `{"name": "...", "description": "..."}` | `Playlist` |
| `DELETE` | `/api/v1/playlists/{id}` | — | `204 No Content` |
| `POST` | `/api/v1/playlists/{id}/tracks` | `{"track_ids": [...], "album_id": null, "from_zone_id": null, "position": null}` | `PlaylistDetail` |
| `DELETE` | `/api/v1/playlists/{id}/tracks/{item_id}` | — | `PlaylistDetail` |
| `POST` | `/api/v1/playlists/{id}/reorder` | `{"item_ids": ["item-2", "item-1"]}` | `PlaylistDetail` |
| `GET` | `/api/v1/playlists/{id}/export.m3u8` | — | `audio/x-mpegurl; charset=utf-8` |
| `POST` | `/api/v1/playlists/import/m3u` | `{"name": "...", "content": "#EXTM3U\n...", "playlist_id": null}` | `201 Created` `PlaylistImportReport` |
| `GET` | `/api/v1/plugins/{id}/source/playlists` | — | `RemotePlaylistSummary[]` |
| `POST` | `/api/v1/plugins/{id}/source/playlists/import` | `{"external_id": "pl-1", "name": null, "playlist_id": null}` | `201 Created` `PlaylistImportReport` |
| `POST` | `/api/v1/zones/{id}/play-playlist` | `{"playlist_id": "...", "start_index": 0, "shuffle": false}` | `SignalPath` (or `422`) |

