# Music Sources, Library & Playlists

Resonance unifies local folders, NAS mounts, and music-source plugins (Subsonic/OpenSubsonic, Plex, Jellyfin, Emby) into a single searchable library with FTS5 search, Focus filters, cover art caching, and mixed-source playlists.

---

## Supported Local Audio Formats

- **Lossless**: FLAC, ALAC (M4A), WAV, AIFF *(locally decoded for direct DACs, RASP, and DSP)*; WavPack and DSD (DSF/DFF) *(indexed and streamed as original unmodified bytes to network streamers with native decoding such as MPD Direct and SlimProto)*
- **Lossy**: MP3, AAC, Ogg Vorbis *(locally decoded)*; Opus *(indexed and streamed as original bytes to network streamers such as MPD Direct)*

Add music folders in **Settings → Library & Storage**, in `config.toml`, or via `resonance-cli add-folder <path>`. Live OS filesystem watching keeps local music folders updated automatically (mounted NAS shares are intentionally excluded from OS watchers and refreshed on demand or via scheduled scans).

---

## Network Attached Storage (SMB / NFS)

Mount remote SMB/CIFS and NFS shares (Synology, TrueNAS, Unraid, Samba, Linux NFS, etc.) directly into your server library, with support for both guest/unauthenticated and authenticated shares.

- SMB passwords are written to a temporary `0600` credentials file for `mount -t cifs` and removed immediately after mounting (never passed in process arguments or returned over the API).
- Mounts default to read-only (`ro`).
- On Linux, install `cifs-utils` and/or `nfs-utils`. In desktop sessions, mounting and unmounting automatically elevate only the mount call via Polkit (`pkexec`) so Resonance itself runs unprivileged. On headless servers, `resonance-server.service` ships with `AmbientCapabilities=CAP_SYS_ADMIN` (direct-syscall mounting in that mode requires NFSv4; NFSv3 requires userspace `mount.nfs` or pre-mounting via `/etc/fstab` and adding the mount directory as a regular library folder).
- On macOS, SMB (`mount_smbfs`) and non-reserved-port NFS (`mount_nfs`) mount unprivileged into user-owned directories; NFS exports requiring reserved ports prompt via the standard macOS administrator dialog.
- On Windows, SMB connects unprivileged via `net.exe use` directly to `\\host\share` (or an optional drive letter); NFS uses Windows' optional *Client for NFS* (`mount.exe`) on Windows Pro/Enterprise.

### Connecting via GUI

Open **Settings → Library & Storage → Network Attached Storage (NAS — SMB / NFS)**, select **SMB / CIFS** or **NFS**, choose guest or authenticated access, fill in the host and share/export path, and connect.

### Connecting via CLI

```bash
# Guest SMB share
resonance-cli add-smb --name "NAS Public" --host 192.168.1.20 --share music --version 3.0

# Authenticated SMB share (prefer --password-file or RESONANCE_SMB_PASSWORD over inline passwords)
resonance-cli add-smb --name "NAS Lossless" --host 192.168.1.20 --share media/flac \
  --username user --password-file ~/.config/resonance/smb-password --domain WORKGROUP --version 3.1.1

# Unauthenticated NFS share
resonance-cli add-nfs --name "TrueNAS NFS" --host 192.168.1.30 --export /mnt/pool/music --version 4.2

# Authenticated NFSv4 share (Kerberos: krb5, krb5i, or krb5p)
resonance-cli add-nfs --name "TrueNAS Secure" --host 192.168.1.30 --export /mnt/pool/masters \
  --sec krb5i --version 4.2

# Manage shares
resonance-cli shares
resonance-cli test-share <share-id>
resonance-cli unmount-share <share-id>
resonance-cli mount-share <share-id>
resonance-cli remove-share <share-id>
```

---

## Third-Party Music Servers (Plugins)

Resonance Core manages local folders and SMB/NFS NAS mounts directly. Support for third-party music servers — including **Subsonic / OpenSubsonic** (Navidrome, Gonic, Airsonic), **Plex**, **Jellyfin**, and **Emby** — is provided through isolated official music-source plugins under **Settings → Plugins** (see [`PLUGINS.md`](./PLUGINS.md)).

### Subsonic / OpenSubsonic Plugin (`org.resonance.source.subsonic`)

- **Original Stream Retrieval**: Audio requests use `GET /rest/stream?id=<songId>&format=raw` without `maxBitRate` so upstream servers return the original file.
- **Response Validation**: Upstream headers and byte lengths are checked before playback; unexpected transcoding or MIME downgrades are refused.
- **Authentication**: Supports standard Subsonic salted MD5 (`username` + `password`) and OpenSubsonic API keys.

```bash
resonance-cli plugin install-reference org.resonance.source.subsonic
resonance-cli plugin enable org.resonance.source.subsonic
```

---

## Lyrics & Metadata Enrichment

Local embedded tags and sidecar `.lrc` files are always read locally with no network access. Optional online enrichment via [LRCLIB](https://lrclib.net) (time-synchronized lyrics) and [MusicBrainz](https://musicbrainz.org) (artist biographies, liner notes, labels, catalog numbers, and MusicBrainz IDs) is **opt-in** (`false` by default):

- **Easy Opt-In**: Enable either provider directly from the **Now Playing → Lyrics** screen (LRCLIB) or **Now Playing → About** screen (MusicBrainz), under **Settings → Lyrics & Metadata**, in `config.toml` (`metadata.enable_lrclib_lyrics = true` / `metadata.enable_musicbrainz = true`), or via `resonance-cli set-metadata-settings --lrclib true --musicbrainz true` (inspect current settings with `resonance-cli metadata-settings` and run batch enrichment with `resonance-cli enrich`).
- **Extensible via Metadata Plugins**: Install optional `metadata_provider` `.rplugin` packages (such as the official **Wikipedia** plugin `org.resonance.metadata.wikipedia` for band/album photo galleries and summaries, or third-party lyrics providers). Plugin payloads and re-encoded gallery images are stored in a dedicated cache database separate from your core library database, and are purged automatically if you clear the plugin's cache or uninstall it.
- **Cached Server-Side**: Fetched lyrics and metadata are stored in SQLite so each track, album, or artist is only queried once. Rate limits and `Retry-After` responses back off cleanly.
- **Read-Only Audio Files by Default**: `write_enriched_metadata_to_files` defaults to `false`, leaving audio files on disk untouched. Setting it to `true` (in `config.toml`, **Settings → Lyrics & Metadata**, or `resonance-cli set-metadata-settings --write-to-files true`) writes missing or richer tags back to local files from the local cache without altering audio samples.

---

## Server-Side Playlists

Playlists are stored on `resonance-server` and shared across all connected clients. A single playlist can freely mix tracks from local folders, NAS mounts, Subsonic, Plex, Jellyfin, and Emby.

- **M3U / M3U8**: Export any playlist as `.m3u8` or import existing `.m3u`/`.m3u8` files using two-pass batched lookup (exact path matching first, then normalized metadata matching) so large playlists resolve efficiently against your library.
- **Remote Source Import**: Import existing playlists from connected Subsonic, Plex, Jellyfin, and Emby servers.
- **Collaborative Playlists**: Share live multi-user playlists across independent Resonance servers using the optional `resonance-rooms` companion (see [`ROOMS.md`](./ROOMS.md)).

```bash
resonance-cli playlist list
resonance-cli playlist create "Late Night Jazz"
resonance-cli playlist add <playlist-id> --track <track-id>
resonance-cli playlist play <zone-id> <playlist-id>
resonance-cli playlist export-m3u <playlist-id> --output late-night-jazz.m3u8
resonance-cli playlist import-m3u late-night-jazz.m3u8
resonance-cli playlist list-plugin org.resonance.source.subsonic
resonance-cli playlist import-plugin org.resonance.source.subsonic <external-playlist-id>
```

---

## In-Library Discovery

Open **Discover** from the top bar (next to **Rescan**) to surface forgotten albums, dormant favorites, and unplayed cuts already in your library.

- **Local Listening Telemetry**: Tracks completed plays, early skips, and explicit feedback (Love, Snooze, Hide) locally in SQLite so genuinely forgotten music is distinguished from tracks you tend to skip.
- **Metadata Graph, Diversity & Caching**: Uses cached MusicBrainz tags, record labels, composers, eras, and Maximal Marginal Relevance (MMR) re-ranking to build varied mixes across six lenses (*Hidden Gems*, *Forgotten Favorites*, *Fresh Mix*, *Sonic Neighbors*, *Deep Dive*, and *Dusty Albums*). Overview computations are single-flight deduplicated and cached for 60 seconds keyed by `library_version` (invalidated automatically when tracks, telemetry, or feedback change, or bypassed on demand via `?refresh=true`).
- **Local Audio Analysis (On by Default)**: Extracts tempo (BPM), spectral brightness, warmth, energy, and dynamic range locally on the server in pure Rust without modifying files or making external requests. Disable under **Settings → Discovery** (`discover.enable_audio_analysis = false`) on low-power hosts.
- **ListenBrainz Artist Similarity (Opt-In)**: Off by default (`discover.enable_listenbrainz_similarity = false`). When enabled, Resonance queries public ListenBrainz Labs similarity by cached MusicBrainz artist IDs, caches results in SQLite, and intersects them with unplayed artists in your library—no account or API key required.
- **Autoplay (Queue Continuation)**: Optional per-zone toggle (`∞` in the transport deck, **Autoplay: On/Off** on the Queue page, `POST /api/v1/zones/{id}/autoplay`, or `resonance-cli autoplay <zone_id> on`). When enabled and Repeat is off, finishing your queue automatically appends a randomized blend of acoustically similar tracks (anchored on what you just listened to) and Discover feed picks (random cuts from dormant/untouched albums, Hidden Gems, Forgotten Favorites, and Rediscover Artists). Autoplay avoids suggesting two tracks from the same artist while unseen artists remain, and resets cleanly whenever you clear the queue or start a new album/track/playlist—remaining dormant until your new queue finishes.
- **Save as Playlist**: Any generated discovery mix can be played directly or saved as a persistent server-side playlist.

```bash
resonance-cli smart-discover show --lens hidden_gems --limit 15
resonance-cli smart-discover settings
resonance-cli smart-discover set-settings --listenbrainz false --audio-analysis true
resonance-cli smart-discover analyze
resonance-cli autoplay <zone_id> on
```

