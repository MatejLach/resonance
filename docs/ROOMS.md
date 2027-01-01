# Collaborative Playlist Rooms (`resonance-rooms`)

`resonance-rooms` is an optional companion daemon that connects independent Resonance servers over encrypted peer-to-peer QUIC (`iroh`) so multiple people can collaborate on shared playlists without sharing audio files or opening router ports.

---

## How It Works

- **Companion Daemon**: `resonance-rooms` runs alongside a Resonance server and communicates with it over Resonance's REST and WebSocket APIs (`http://127.0.0.1:8765` by default).
- **Metadata Matching**: Rooms synchronize compact track descriptors (title, artist, album, duration, ISRC, MusicBrainz Recording ID) — no audio files or streams are transferred between peers.
- **Cross-Source Library Matching**: Each peer matches room tracks against a 30-second TTL-cached `LibraryIndex` (automatically invalidated on library scan, plugin sync, or WebSocket lag events) across local folders, NAS mounts, Subsonic, Plex, Jellyfin, and Emby. When multiple copies exist, the highest-resolution lossless copy is chosen.
- **Linked Resonance Playlists**: Every joined room is materialized as a normal server-side Resonance playlist using diff-based local playlist reconciliation. Adding, removing, or reordering tracks in that playlist from the Desktop GUI, CLI, or another client propagates to all peers in the room.
- **Conflict-Free Delta Sync**: Concurrent and offline edits converge deterministically using Lamport-clock LWW-element sets with base-62 fractional ordering keys. Anti-entropy sync tracks per-peer acknowledged operations (`peer_known_op_ids`) to send delta-only batches, recovers automatically from peer state resets via `requested_op_ids`, chunks large histories into `3 MiB` payload frames (within the `8 MiB` `MAX_WIRE_FRAME_BYTES` ceiling, using `has_more` across up to 64 rounds per session), and skips already-known `op_id` entries before Ed25519 signature verification.

---

## Where to Run `resonance-rooms` (Deployment Modes)

Run **one** `resonance-rooms` daemon per Resonance server. Where it should live depends on how you run Resonance:

### 1. Headless Server on a NAS / Home Server (Recommended: run on the NAS)
When `resonance-server` runs on an always-on NAS, mini-PC, or Raspberry Pi, **run `resonance-rooms` on that same NAS/server** pointed at local loopback (`--server http://127.0.0.1:8765`) — on Linux, enable the system unit (`sudo systemctl enable --now resonance-rooms.service`, see [Running as a Background Service](#running-as-a-background-service-linux-systemd)):

- **Always-on P2P sync**: Your rooms stay online 24/7 even when your desktop or laptop is asleep or shut down, so edits from friends sync immediately.
- **Loopback server access**: `resonance-rooms` talks to `resonance-server` over `127.0.0.1:8765` with zero LAN latency and works even when `server.enable_lan_api = false`.
- **Automatic visibility on every client**: Because joined rooms become normal server-side playlists, your Desktop GUI, `resonance-cli`, and any other client connected to the NAS see and edit those playlists automatically — no `resonance-rooms` installation needed on client machines.

To create, join, or inspect rooms when `resonance-rooms` runs on your NAS:
- **Via SSH CLI (recommended, keeps port `8767` loopback-only)**: SSH into the NAS and run `resonance-rooms create ...` or `resonance-rooms join ...`.
- **Via Desktop GUI over an SSH tunnel (zero LAN exposure)**: Forward the control port (`ssh -N -L 8767:127.0.0.1:8767 user@nas`), then open **Playlists → Collaborative Rooms** in the Desktop GUI — it detects `http://127.0.0.1:8767` automatically.
- **Via Desktop GUI on a LAN/VPN**: Start the daemon on the NAS with `--bind 0.0.0.0 --port 8767` and protect its HTTP control API with an optional bearer token (`RESONANCE_ROOMS_AUTH_TOKEN`, `--api-token-file`, or `--api-token`), then launch the Desktop GUI with `RESONANCE_ROOMS_URL=http://<nas-ip>:8767` and `RESONANCE_ROOMS_AUTH_TOKEN=<token>`.

### 2. All-in-One Desktop Mode
When using the all-in-one `resonance` desktop app (with its embedded server on `127.0.0.1:8765`), run `resonance-rooms serve --server http://127.0.0.1:8765` on the same machine — or enable the `systemd --user` service (`systemctl --user enable --now resonance-rooms.service`). The Desktop GUI detects it automatically on `http://127.0.0.1:8767` under **Playlists → Collaborative Rooms**.

### 3. Alternative: Running `resonance-rooms` on a Desktop / Laptop Client Against a Remote Server
If you cannot install `resonance-rooms` on your NAS, or prefer rooms sync to run **only while your desktop/laptop session is active** rather than 24/7 on the server, run `resonance-rooms` as your desktop user alongside remote `resonance-gui` pointed at the remote server:

```bash
resonance-rooms serve --server http://<nas-ip>:8765 --name "Alice"
```

On Linux, use the `systemd --user` service (`systemctl --user enable --now resonance-rooms.service`) with a drop-in override setting `--server http://<nas-ip>:8765` (see [Desktop or Laptop User Session](#desktop-or-laptop-user-session)). Because the user service listens on `127.0.0.1:8767` on your laptop, `resonance-gui` detects it automatically under **Playlists → Collaborative Rooms** whenever you are logged in.

Keep two things in mind with this setup:
- Your server must have `server.enable_lan_api = true` in `config.toml`. If your server also sets `server.auth_token`, pass it to `resonance-rooms serve` via `RESONANCE_AUTH_TOKEN` (recommended, e.g. in `~/.config/resonance/rooms.env`), `--server-token-file <path>`, or `--server-token <token>` — this works in both loopback NAS mode and remote desktop mode.
- P2P sync only runs while that desktop/laptop user session is active (offline edits still converge via CRDTs when it comes back online). Do not run a second `resonance-rooms` daemon against the same `resonance-server`.

---

## Networking & Relays

`resonance-rooms` uses [`iroh`](https://iroh.computer/) over QUIC:

- **Direct P2P**: Peers establish direct UDP/QUIC connections (`direct_p2p`) with automatic NAT hole punching whenever possible.
- **Encrypted Relay Fallback**: Behind strict symmetric NAT or Carrier-Grade NAT (CGNAT), connections transparently fall back to an end-to-end encrypted relay (`relayed_encrypted`) and upgrade back to direct P2P when a direct path becomes available.
- **Custom Relay Support**: Uses `iroh`'s public relays by default, or point participants at your own `iroh-relay` instance with `--relay-url https://relay.example.com`.

---

## Security & Room Isolation

- **Dedicated QUIC ALPN**: Room traffic uses `/resonance/rooms/1`; connections using any other protocol identifier are rejected during the TLS handshake.
- **Post-Quantum Hybrid Transport (`X25519MLKEM768`)**: Every TLS and QUIC handshake (peer-to-peer connections, relay connections, and DNS/Pkarr discovery) strictly enforces the `X25519MLKEM768` hybrid key exchange group and rejects classical-only fallback. Self-hosted `iroh-relay` servers must support `X25519MLKEM768`.
- **Ed25519 Peer Identity**: Each daemon creates a persistent `identity.key` (mode `0600` on Unix) used for QUIC authentication and signing every CRDT operation.
- **Per-Room Secret**: Each room has a random 256-bit secret carried only in its private `resonance-room://v1/...` invite link.
- **Mutual Handshake & Payload Encryption**: Both sides verify a keyed BLAKE3 MAC bound to `(room_id, peer_id, nonce)` and encrypt payloads with ChaCha20-Poly1305 AEAD (`AAD = room_id`) inside QUIC TLS 1.3. Relays cannot inspect playlist names, track metadata, or room contents.

Treat `resonance-room://v1/...` invite links as private group keys and share them over an encrypted channel.

---

## Quick Start

### 1. Start the Daemon

```bash
resonance-rooms serve \
  --server http://127.0.0.1:8765 \
  --name "Alice"
```

The daemon exposes a local control API on `http://127.0.0.1:8767`. The Resonance Desktop GUI detects it automatically under **Playlists → Collaborative Rooms**.

Optional bearer authentication:
- **Connecting to a protected `resonance-server`**: Set `RESONANCE_AUTH_TOKEN`, or pass `--server-token-file <path>` (or `--server-token <token>`).
- **Protecting `resonance-rooms`'s HTTP control API** (recommended when using `--bind 0.0.0.0`): Set `RESONANCE_ROOMS_AUTH_TOKEN`, or pass `--api-token-file <path>` (or `--api-token <token>`). CLI subcommands (`status`, `list`, `create`, `join`, …) and the Desktop GUI read `RESONANCE_ROOMS_AUTH_TOKEN` automatically (CLI also accepts `--rooms-token-file` / `--rooms-token`).

### 2. Create a Room & Share an Invite

Use **Playlists → Collaborative Rooms → Create Room** in the GUI, or run:

```bash
resonance-rooms create "Friday Jazz Club" --description "Shared lossless picks"
```

This prints a `resonance-room://v1/...` invite link and creates a linked Resonance playlist.

### 3. Join a Room

Paste the invite link into **Playlists → Collaborative Rooms → Join Invite**, or run:

```bash
resonance-rooms join "resonance-room://v1/..."
```

Matched tracks appear in the linked Resonance playlist immediately. Tracks not present in a member's library remain tracked in the room as unmatched without disrupting playlist order.

### 4. CLI Management

```bash
resonance-rooms status
resonance-rooms list
resonance-rooms show <room_id>
resonance-rooms add-track <room_id> <track_id>
resonance-rooms move-entry <room_id> <entry_id> 0
resonance-rooms remove-entry <room_id> <entry_id>
resonance-rooms sync <room_id>
resonance-rooms invite <room_id>
resonance-rooms leave <room_id>
```

---

## Running as a Background Service (Linux `systemd`)

The `resonance-rooms` Arch package installs both a **system service** (for 24/7 headless servers) and a **`systemd --user` service** (for desktops and laptops running alongside `resonance` or remote `resonance-gui`). Both unit files are also available under [`packaging/arch/resonance-rooms/`](../packaging/arch/resonance-rooms/).

### Headless Server / NAS (System Service — 24/7)

If you installed `resonance-rooms` on the same headless host as `resonance-server` (or copied [`packaging/arch/resonance-rooms/resonance-rooms.service`](../packaging/arch/resonance-rooms/resonance-rooms.service) to `/etc/systemd/system/`):

```bash
sudo systemctl enable --now resonance-rooms.service
journalctl -u resonance-rooms.service -f
```

The system unit runs login-free with `DynamicUser=yes`, `StateDirectory=resonance-rooms` (persisting `identity.key` and `rooms.db` in `/var/lib/resonance-rooms`), `ProtectSystem=strict`, and `ProtectHome=true`. Optional bearer tokens (`RESONANCE_AUTH_TOKEN` and/or `RESONANCE_ROOMS_AUTH_TOKEN`) can be placed in `/etc/resonance/rooms.env` (`chmod 600`). To set a display name, bind on the LAN, or configure a custom relay, add a drop-in override:

```bash
sudo systemctl edit resonance-rooms.service
```

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/resonance-rooms serve --server http://127.0.0.1:8765 --bind 127.0.0.1 --port 8767 --data-dir /var/lib/resonance-rooms --name "Living Room NAS"
```

```bash
sudo systemctl restart resonance-rooms.service
```

### Desktop or Laptop User Session

Use the `systemd --user` unit ([`packaging/arch/resonance-rooms/resonance-rooms-user.service`](../packaging/arch/resonance-rooms/resonance-rooms-user.service), installed as `/usr/lib/systemd/user/resonance-rooms.service`) when running `resonance-rooms` as the same logged-in user as `resonance` (All-in-One) or remote `resonance-gui` on a laptop — rooms sync automatically while your desktop session is active and stop cleanly when you log out or suspend:

```bash
# Optional: store auth tokens in ~/.config/resonance/rooms.env
mkdir -p ~/.config/resonance
printf 'RESONANCE_AUTH_TOKEN=replace-with-server-token\n' > ~/.config/resonance/rooms.env
chmod 600 ~/.config/resonance/rooms.env

# If connecting from a laptop to a remote resonance-server (omit for All-in-One localhost):
systemctl --user edit resonance-rooms.service
```

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/resonance-rooms serve --server http://192.168.1.50:8765 --bind 127.0.0.1 --port 8767 --name "Alice"
```

```bash
systemctl --user enable --now resonance-rooms.service
journalctl --user -u resonance-rooms.service -f
```

State is stored in `~/.local/share/resonance-rooms/` (`identity.key` and `rooms.db`), and `resonance-gui` on the same machine discovers `http://127.0.0.1:8767` automatically under **Playlists → Collaborative Rooms**.

---

## Self-Hosting an `iroh-relay` (Optional)

To run your own relay on a Linux VPS with a domain such as `relay.example.com`:

```bash
cargo install iroh-relay
```

Create `/etc/iroh-relay.toml`:

```toml
enable_relay = true
http_bind_addr = "[::]:80"
enable_quic_addr_discovery = true

[tls]
https_bind_addr = "[::]:443"
cert_mode = "LetsEncrypt"
hostname = "relay.example.com"
contact = "admin@example.com"
prod_tls = true
```

Start the relay with `iroh-relay --config-path /etc/iroh-relay.toml`, then pass `--relay-url https://relay.example.com` to `resonance-rooms serve`. Make sure the relay runs an `iroh-relay` version whose TLS stack supports `X25519MLKEM768` hybrid key exchange, because `resonance-rooms` rejects classical-only TLS handshakes.

For local LAN-only operation without a relay, pass `--disable-relay`.

---

## Local HTTP Control API (`127.0.0.1:8767`)

Third-party clients can manage rooms over the daemon's versioned JSON control API (`api_version: 1`):

- **Error envelope**: Every error returns JSON `{ "code": "<snake_case>", "error": "<message>" }` matching Resonance Core (`unauthorized`, `forbidden_origin`, `not_found`, `invalid_argument`).
- **Authentication & CORS**: When an API bearer token is configured, every `/api/v1/*` route requires `Authorization: Bearer <token>` (unauthenticated calls return `401 Unauthorized` with `WWW-Authenticate: Bearer`). Cross-origin browser requests (`Origin` header that does not match `Host`, except loopback `Origin` against a loopback `Host`) are rejected with `403 Forbidden`.

| Method & Path | Success | Description |
|---|---|---|
| `GET /api/v1/status` | `200 OK` | Daemon `version`, `api_version`, `peer_id`, `display_name`, `resonance_server_url`, `resonance_connected`, `relay_mode`, `relay_url`, `direct_addrs`, `room_count` |
| `GET /api/v1/rooms` | `200 OK` | Array of `RoomSummary` objects (match counts, peer connection states `direct_p2p` / `relayed_encrypted` / `offline`, `local_playlist_id`, and `invite_uri`) |
| `POST /api/v1/rooms` | `201 Created` | Create a room (`{ "name": "...", "description": "..." }`); returns `RoomDetail` |
| `POST /api/v1/rooms/join` | `201 Created` | Join via invite URI (`{ "invite_uri": "resonance-room://v1/..." }`); returns `RoomDetail` |
| `GET /api/v1/rooms/{id}` | `200 OK` | `RoomDetail` (`summary` + ordered `entries` with `entry_id`, `position`, `track` descriptor, `added_by`, `added_at`, `matched_track_id`, `matched_source`, `matched_format`, and `match_confidence`: `exact_music_brainz` / `exact_isrc` / `artist_title_album` / `artist_title_duration` / `artist_title` / `unmatched`) |
| `PUT /api/v1/rooms/{id}` | `200 OK` | Update room name or description (`{ "name": "...", "description": "..." }`); returns `RoomDetail` |
| `DELETE /api/v1/rooms/{id}` | `204 No Content` | Leave the room and remove local room state |
| `POST /api/v1/rooms/{id}/sync` | `200 OK` | Trigger an immediate sync with all known peers; returns `{ "synced_peers": N, "room": RoomDetail }` |
| `POST /api/v1/rooms/{id}/tracks` | `200 OK` | Add a track by local `{ "track_id": "..." }` or explicit `{ "track": PortableTrackDescriptor }`; returns `RoomDetail` |
| `DELETE /api/v1/rooms/{id}/tracks/{entry_id}` | `200 OK` | Remove an entry from the room; returns `RoomDetail` |
| `POST /api/v1/rooms/{id}/tracks/{entry_id}/move` | `200 OK` | Move an entry to zero-based `position` (`{ "position": 0 }`); returns `RoomDetail` |
