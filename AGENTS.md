# Agent Notes

Resonance is an audiophile (bit-perfect by default) music player, streamer-aware music server, library manager, and GPU-accelerated desktop client written in Rust (Edition 2024, `AGPL-3.0-or-later`) for Linux, macOS, and Windows.

## Core Invariants

- **Bit-perfect truthfulness**: Never silently resample, truncate bit depth, or apply software volume attenuation on a path reported as bit-perfect — across Linux (ALSA `hw:X,Y`), macOS (CoreAudio Hog + Integer Mode), Windows (WASAPI Exclusive), `resonance-bridge`, and network renderers. If a target cannot reproduce the source format unmodified, surface the incompatibility (`422` / `bit_perfect_blocked`) in the Signal Path instead of hiding it.
- **Hardware-synchronized multi-room grouping only**: Only permit grouping zones that share a hardware-locked synchronization domain — **RASP** (`RASP + RASP`: local DACs, embedded client-local bridges, standalone `resonance-bridge`, Volumio 4 plugin) or **Sonos Native** (`Sonos + Sonos` via `x-rincon:` hardware bonding). Strictly reject cross-protocol groups and solo-only protocols (OpenHome, UPnP/DLNA, MPD Direct, SlimProto, AirPlay 1, Google Cast) with `400 Bad Request` (`InvalidArgument`). Never re-introduce un-disciplined or cross-protocol group sync.
- **Fixed volume by default**: Zones default to fixed output unless the renderer reliably reports variable hardware control (MPD, Sonos `GetOutputFixed`, Google Cast `controlType`) or the user enables software volume DSP. Do not add speculative probes for protocols that do not reliably expose fixed/variable state.
- **API and ABI v1 stability**: REST (`/api/v1/*`), WebSocket (`/api/v1/events`), Bridge API (`/api/v1/*`), RASP v1 wire protocol, Rooms API (`/api/v1/*`), and WASM Plugin ABI `v1` are public contracts. Changes must remain backward-compatible: preserve wire shapes, the `{ "code", "error" }` error envelope on Server and Rooms APIs (`{ "error", "bit_perfect_blocked" }` on Bridge API), and `{ items, total, limit, offset, has_more }` pagination with `X-Total-Count`.
- **Crate and deployment boundaries**:
  - Keep `resonance-gui` compiling in both All-in-One mode (default `embedded-server`) and GUI-only Remote Client mode (`--no-default-features`, no SQLite/server, retains local DAC playback and embedded RASP bridge).
  - Keep P2P networking (`iroh`) isolated inside `resonance-rooms`; do not pull P2P dependencies into `resonance-server` or `resonance-gui`.
  - Keep proprietary renderer protocols (Sonos, Cast, AirPlay) and third-party media servers (Subsonic, Plex, Jellyfin, Emby) inside sandboxed WASM plugins under `plugins/`, not hard-coded into core.
- **Security boundaries**: `/api/v1/*` binds loopback-only unless `server.enable_lan_api = true`, enforces `Authorization: Bearer` when `server.auth_token` is set, rejects cross-origin browser requests (`403`), and never accepts caller-chosen mount paths or arbitrary mount options. Keep `/stream/*` and artwork endpoints reachable on the LAN for renderers.
- **Privacy-first, local-first design**: Perform audio analysis, similarity indexing, search, and listening history locally by default. External online enrichment (such as ListenBrainz discovery similarity, MusicBrainz metadata, or LRCLIB lyrics) must remain opt-in; never phone home or send user library/listening data without explicit consent.
- **Balanced efficiency**: Scale cleanly to libraries with 100k+ tracks using indexed queries, bounded paged UI views, and smooth scrolling, without hogging the host CPU or memory. Bound background worker concurrency for scans, artwork processing, and plugin syncs so Resonance stays polite alongside other processes.
- **No unsolicited defaults**: Do not auto-populate library folders the user did not add, and remember user state such as the previously active output zone across launches.

## Quality Rules

- Keep code small, direct, and easy to read. Prefer a clean structural fix over fragile patches, dead code, or needless abstraction.
- Avoid LLMisms in code, comments, UI text, CLI output, and docs:
  - Do not write numbered-list comments (`// 1.`, `// 2.`).
  - Do not write filler claims or hype words (`100%`, `seamlessly`, `robust`, `comprehensive`, `battle-tested`, `enterprise-grade`).
  - Do not comment obvious code. Only comment *why* when hardware behavior, protocol quirks, locking order, or lifetime rules are not clear from reading the code.
  - Keep UI and CLI copy concise and human. Sanitize raw protocol, SOAP, XML, or JSON error dumps before showing them to end users (GUI/CLI).
- Keep edits surgical: do not reformat or rewrite unrelated code or strip unrelated existing comments.
- Add regression tests for bug fixes, bit-perfect enforcement changes, API/WebSocket behavior, plugin ABI/metering changes, and UI state logic.
- Document every new or changed API in the same change — including REST routes, query parameters, request/response DTOs, enums, WebSocket `ServerEvent` variants, `resonance-bridge` routes, RASP wire frames, `resonance-rooms` control endpoints, `resonance-client` methods, and WASM Plugin ABI capabilities/ops — and verify with the OpenAPI contract tests before finishing.

## Layout

- `crates/resonance-core`: Shared domain types, config schema, API envelopes, version metadata.
- `crates/resonance-db`: SQLite schema, migrations, FTS5 search, batched library/playlist persistence.
- `crates/resonance-library`: Local folder scanning, NAS mounts (SMB/NFS), metadata/artwork extraction, enrichment.
- `crates/resonance-audio`: Platform DAC backends (ALSA, CoreAudio, WASAPI), Symphonia decoding, optional DSP pipeline, RASP continuous-clock hardware sink (`rasp_sink.rs`), bit-perfect enforcement, passive metering.
- `crates/resonance-protocol`, `crates/resonance-upnp`, `crates/resonance-renderers`: Core renderer traits (`SyncGroupDomain`), RASP UDP/TCP wire protocol (`rasp.rs`), RASP client (`rasp_client.rs`), and built-in open streaming protocols (SlimProto, UPnP/DLNA, OpenHome, MPD, Resonance Bridge) and discovery.
- `crates/resonance-plugins`, `crates/resonance-plugin-sdk`: `wasmi` WASM sandbox, `.rplugin` packaging, Plugin ABI `v1` host/guest interface (including `native_group_sync` / `join_group` / `leave_group` for native hardware ecosystems such as Sonos).
- `crates/resonance-playback`: Zone state machine, queue, RASP multi-room coordinator (`rasp_group.rs`), strict same-protocol hardware grouping (`group.rs`), solo acoustic VU estimator (`sync.rs`), Signal Path tracking.
- `crates/resonance-server`: Axum HTTP REST/streaming server, WebSocket event bus, auth/LAN middleware, API contract tests.
- `crates/resonance-client`: Rust HTTP/WebSocket SDK (`ResonanceClient`, `RoomsCompanionClient`).
- `crates/resonance-cli`: Terminal controller (`resonance-cli`).
- `crates/resonance-gui`: GPUI desktop app (`resonance` binary, All-in-One and `--no-default-features` remote mode with embedded RASP bridge).
- `crates/resonance-bridge`: Standalone headless network DAC endpoint (`resonance-bridge`) with Bridge HTTP API v1 and RASP UDP/TCP servers (`rasp_server.rs`).
- `crates/resonance-rooms`: Standalone P2P collaborative playlist daemon/CLI (`resonance-rooms`).
- `plugins/`: Official reference WASM plugins (DSP, music sources, proprietary renderers including Sonos native `x-rincon:` bonding, metadata/discover/observer providers), excluded from the main Cargo workspace.
- `docs/`: User guides, architecture, and OpenAPI 3.1 specs (`docs/api/openapi.{yaml,json}`, `bridge-openapi.{yaml,json}`).
- `packaging/arch/`, `packaging/macos/`, `packaging/windows/`, `packaging/volumio-resonance-bridge/`: Split Arch Linux `PKGBUILD`s + systemd units, macOS `.dmg` bundler, Windows Inno Setup script + branding assets, and the Volumio 4 (Debian Bookworm) Resonance Bridge plugin.
- `site/`, `scripts/`: Static website generator (`scripts/build-site.mjs`), installers (`install.sh`, `install.ps1`), Volumio plugin bundler (`scripts/pack-volumio-plugin.sh`), release/WinGet manifest generators, and helper scripts.

This list is a map, not exhaustive — read the relevant files before editing.

## Coupled Files

- **Server REST API (`/api/v1/*`, query params, DTOs, enums)**: Update `docs/api/openapi.yaml`, `docs/api/REST_API.md`, and `crates/resonance-client` (when adding client-facing endpoints), regenerate `docs/api/openapi.json` with `./scripts/sync-openapi-json.sh`, and run `cargo test --locked -p resonance-server --test api_contract` to verify route parity, query params, enums, DTO fields/types, live HTTP conformance, and YAML/JSON parity.
- **WebSocket Events API (`ServerEvent` / `/api/v1/events`)**: Update `docs/api/WEBSOCKET_EVENTS.md` (and `docs/api/openapi.yaml` + `./scripts/sync-openapi-json.sh` if referenced) and run `cargo test --locked -p resonance-server --test api_contract`.
- **Bridge HTTP API & RASP wire protocol (`resonance-bridge`, `crates/resonance-protocol/src/rasp.rs`)**: Update `docs/api/bridge-openapi.yaml`, `docs/api/RASP_PROTOCOL.md`, `docs/BRIDGE.md` (when user-facing flags/behavior change), and `packaging/volumio-resonance-bridge/` (which consumes `/api/v1/devices`, `/state`, and `/stop`), regenerate `docs/api/bridge-openapi.json` with `./scripts/sync-openapi-json.sh`, and run `cargo test --locked -p resonance-server --test api_contract`.
- **Rooms HTTP control API (`resonance-rooms`)**: Update `docs/ROOMS.md` and `RoomsCompanionClient` in `crates/resonance-client` when adding or changing endpoints.
- **WASM Plugin ABI (`capabilities`, host imports, RPC ops)**: Update `docs/PLUGINS.md`, `crates/resonance-plugin-sdk`, and `plugins/README.md`, then rebuild/pack affected plugins under `plugins/` with `./scripts/build-wasm-plugins.sh` and `./scripts/pack-plugins.sh`.
- **Config options (`ResonanceConfig`)**: Keep `config.example.toml` and relevant user guides in `docs/` in sync.
- **`Cargo.toml` dependencies**: Keep `Cargo.lock` in sync; Arch `PKGBUILD`s build with `--frozen`.
- **Arch packaging files** (`*.service`, `config.toml`, `*.desktop`, `*.sysusers`): Run `./scripts/update-pkgbuild-sums.sh` and check with `./scripts/update-pkgbuild-sums.sh --check`.
- **Website or docs** (`site/`, `docs/`, `scripts/build-site.mjs`): Wire new guides into `scripts/build-site.mjs`, run `node scripts/build-site.mjs`, and inspect affected desktop, tablet, and mobile layouts when changing styles or templates.
- **Windows icon or stacked wordmark SVGs**: Regenerate `packaging/windows/*.ico` and `*.bmp` via `python3 scripts/generate-windows-branding.py`.

## Verification

Run the checks relevant to your change (full CI runs all of these):

```bash
cargo test --locked -p resonance-server --test api_contract -- --nocapture
cargo test --locked --doc -p resonance-client
cargo test --locked --workspace --exclude resonance-gui
cargo test --locked -p resonance-gui --bins
cargo check --locked -p resonance-gui --no-default-features --tests
./scripts/update-pkgbuild-sums.sh --check
node scripts/build-site.mjs
```

### Release-Mode Tests

Arch `PKGBUILD` `check()` runs `cargo test --frozen --release`, and optimized builds surface timing races, unpaced mock sinks draining to EOF before test sleeps wake up, overflow behavior without `debug_assertions`, and tighter concurrency interleavings that debug runs hide. When touching audio playback, sync, DSP, async state machines, or timing-sensitive tests — and before cutting a release — run tests in `--release` mode too:

```bash
cargo test --locked --release --lib --workspace --exclude resonance-gui
cargo test --locked --release -p resonance-gui --bins
```

Use real-time pacing (such as `null://paced-...` in `resonance-audio` mid-playback tests) and deadline-bounded state polling rather than fixed `sleep(...)` assumptions so tests stay deterministic in both debug and `--release` builds.

### Heavy Load & Concurrency Tests

When touching async lifecycle, cancellation, runtime shutdown, locking, SQLite batching, large-library syncs, or WASM host imports, do not rely on a single isolated test run — exercise the parallel and scaling tests under load (and repeat them to expose races or tight timeouts):

```bash
# Parallel full-server E2E (sync cancellation, WebSocket lag/keepalive, WASM host calls)
for i in 1 2 3; do cargo test --locked -p resonance-server --test end_to_end -- --test-threads=8 || break; done

# Large-catalog source sync and heavy chained DSP metering/fuel budgets
cargo test --locked -p resonance-plugins large_catalog
cargo test --locked -p resonance-plugins heavy_dsp

# Large-library SQLite batching, FTS5 search, and concurrent reader/writer contention
cargo test --locked -p resonance-db large_library
cargo test --locked -p resonance-db concurrent_writers

# Multi-peer QUIC P2P mesh convergence and authenticated room sync
cargo test --locked -p resonance-rooms --test p2p_rooms_e2e
```

### GUI Fuzz & Stability Tests

When touching GPUI rendering, custom `canvas`/`PathBuilder` visualizers, sliders, artwork decoding, plugin canvas math, or text sanitizers, run the GUI fuzz and stability tests in both build modes:

```bash
# Run all GUI fuzz and stability tests (All-in-One mode)
cargo test --locked -p resonance-gui --bins fuzz_
cargo test --locked -p resonance-gui --bins decode_and_scale_raster_bgra
cargo test --locked -p resonance-gui --bins append_crash_log

# Verify GUI-only remote client mode compiles and passes the same suite
cargo test --locked -p resonance-gui --no-default-features --bins
```

Workflow for diagnosing and fixing GUI crashes:

- Inspect `crash.log` in the Resonance data directory (`~/.local/share/resonance/crash.log` on Linux, captured automatically by the panic hook in `crates/resonance-gui/src/main.rs`) for panic payloads, source locations, and backtraces from `.desktop` launches. On Linux, check `coredumpctl info resonance` when the process dies from a native Vulkan/Wayland/driver signal rather than a Rust panic.
- Reproduce the fault with a deterministic fuzz or boundary test before fixing it: sweep narrow/zero/negative/non-finite `Bounds`, `NaN`/`Inf` meter or plugin values, inverted `min > max` clamp bounds, malformed/oversized images, and multibyte UTF-8 strings.
- Keep `PathBuilder` inputs behind `finite_canvas_bounds` (GPUI's `lyon_path` asserts `p.x.is_finite()` in release builds), avoid calling `entity.update` synchronously inside `Render::render` (use `window.defer`), and keep decoded artwork bounded in both dimensions and total RAM/GPU bytes.

Do not claim a fix is verified without running the matching check, and state clearly if a platform-specific path (macOS CoreAudio, Windows WASAPI/Inno Setup) could not be exercised on the current host.
