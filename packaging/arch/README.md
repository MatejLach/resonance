# Arch Linux Packaging

Resonance ships five self-contained `PKGBUILD`s under this directory so you can install only the components you need. Desktop and user-scoped services keep configuration in `~/.config/resonance/` and runtime data in XDG data directories (`~/.local/share/resonance/` for desktop/server, `~/.local/share/resonance-rooms/` for user-scoped `resonance-rooms`), while headless system services run login-free (`resonance-server` reads `/etc/resonance/config.toml` with runtime data under `/var/lib/resonance/`, and `resonance-bridge` / `resonance-rooms` ship both system services for headless hosts and `systemd --user` services for desktop/laptop sessions).

| Package | Directory | Contents | Use Case |
|---|---|---|---|
| `resonance-server` | [`resonance-server/`](./resonance-server/PKGBUILD) | `resonance-server`, `resonance-cli`, `/etc/resonance/config.toml`, system service (`resonance` user), `sysusers.d` | Headless server, NAS, or Raspberry Pi (no graphics stack) |
| `resonance-gui` | [`resonance-gui/`](./resonance-gui/PKGBUILD) | `resonance` (`--no-default-features`), `resonance.desktop`, icon | Remote desktop client with local ALSA DAC playback (no embedded server or SQLite) |
| `resonance-bridge` | [`resonance-bridge/`](./resonance-bridge/PKGBUILD) | `resonance-bridge`, system service (recommended for headless hosts), user service (`systemd --user`), `BRIDGE.md` | Headless RASP network DAC endpoint for a Raspberry Pi or spare host |
| `resonance-rooms` | [`resonance-rooms/`](./resonance-rooms/PKGBUILD) | `resonance-rooms`, system service, user service (`systemd --user`), `ROOMS.md` | Optional peer-to-peer collaborative playlist companion |
| `resonance` | [`resonance/`](./resonance/PKGBUILD) | `resonance` (All-in-One), `resonance-server`, `resonance-cli`, `resonance.desktop`, icon, user service (`systemd --user`) | Full desktop client + local server on a single machine |

`resonance-server`, `resonance-gui`, `resonance-bridge`, and `resonance-rooms` have no overlapping files and can be installed independently or side-by-side. `resonance` provides and replaces `resonance-server` and `resonance-gui`.

## Prerequisites

Install `base-devel`, `git`, and a current Rust toolchain (`rust` or `rustup`):

```bash
sudo pacman -S --needed base-devel git rust
```

## Headless Server (`resonance-server`)

```bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance-server
makepkg -si
```

The headless server runs as its own dedicated `resonance` system user (with `audio` group access), reads global configuration from `/etc/resonance/config.toml` (backed up by `pacman` across upgrades), and stores its SQLite database, artwork cache, and plugins under `/var/lib/resonance/`:

```bash
sudo $EDITOR /etc/resonance/config.toml
sudo systemctl enable --now resonance-server.service
journalctl -u resonance-server.service -f
```

See `/usr/share/doc/resonance-server/config.example.toml` for the complete option reference, or pass environment overrides via `/etc/resonance/server.env`.

## Remote Desktop Client (`resonance-gui`)

Builds the desktop client without the embedded server or SQLite, while retaining direct ALSA hardware DAC output on the client machine:

```bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance-gui
makepkg -si
```

Launch against a remote server:

```bash
resonance --connect http://192.168.1.50:8765
```

## All-in-One Desktop (`resonance`)

Installs the desktop client with an embedded server, `resonance-cli`, and the `systemd --user` service:

```bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance
makepkg -si
```

```bash
resonance --music-dir /mnt/music/flac
```

To also run `resonance-server` in the background as your user:

```bash
systemctl --user enable --now resonance-server.service
```

## Network DAC Bridge (`resonance-bridge`)

For a Raspberry Pi (`aarch64`) or dedicated headless host attached to a USB/I2S DAC (system service, recommended — runs login-free with `DynamicUser=yes`, `audio` group access, and optional `/etc/resonance/bridge.env`):

```bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance-bridge
makepkg -si
sudo systemctl enable --now resonance-bridge.service
```

On a desktop or laptop where you want the bridge active only while logged in, enable the `systemd --user` unit instead (reads optional `~/.config/resonance/bridge.env`):

```bash
systemctl --user enable --now resonance-bridge.service
```

The bridge listens on `TCP 8766` (Bridge HTTP API v1), `UDP 8766` (RASP binary clock sync), and `TCP 8768` (RASP binary PCM stream), advertises itself automatically over mDNS (`_resonance-bridge._tcp.local.`), and can be registered manually via `bridge://<host>:8766`. See [`docs/BRIDGE.md`](../../docs/BRIDGE.md) for CLI options, Bearer token setup, service overrides, and firewall ports.

## Collaborative Rooms (`resonance-rooms`)

Build and install the package:

```bash
git clone https://github.com/MatejLach/resonance.git
cd resonance/packaging/arch/resonance-rooms
makepkg -si
```

Choose the systemd service matching your deployment:

- **Headless server / NAS alongside `resonance-server` (24/7 system service, recommended)**: runs login-free with `DynamicUser=yes`, stores identity and room state in `/var/lib/resonance-rooms`, and reads optional tokens from `/etc/resonance/rooms.env`:
  ```bash
  sudo systemctl enable --now resonance-rooms.service
  ```
- **Desktop or laptop user session (`systemd --user` service, active only while logged in)**: ideal for All-in-One desktop mode, or on a laptop running remote `resonance-gui` against a remote `resonance-server` when you prefer rooms to run only while your user session is active (stores state in `~/.local/share/resonance-rooms/`):
  ```bash
  systemctl --user enable --now resonance-rooms.service
  ```
  To point the user service at a remote `resonance-server` or set `--name`, override `ExecStart=` via `systemctl --user edit resonance-rooms.service` and place optional tokens in `~/.config/resonance/rooms.env`.

See [`docs/ROOMS.md`](../../docs/ROOMS.md) for deployment modes, systemd override examples, remote GUI management (SSH tunnel or `RESONANCE_ROOMS_URL`), and relay configuration.

## Clean Chroot Builds

If you build in a clean chroot with `devtools`:

```bash
cd resonance/packaging/arch/<package>
extra-x86_64-build
```

## Building Unreleased Commits Locally

Because each `PKGBUILD` fetches the release tarball `resonance-v${pkgver}-src.tar.gz` from GitHub Releases, running `makepkg` directly before a tag is published (or to test unreleased commits on `main`) requires generating that tarball from your local clone. Use the helper script so the release `PKGBUILD`s stay untouched:

```bash
./scripts/build-arch-local.sh resonance-server -si
./scripts/build-arch-local.sh resonance-gui -si
```

It archives local `HEAD` with the exact `resonance-${pkgver}/` prefix used by the release workflow, runs `makepkg --skipchecksums` with your flags, and removes the temporary tarball when finished.

## Keeping `PKGBUILD` Checksums Up to Date

Each `PKGBUILD` fetches the immutable `resonance-v${pkgver}-src.tar.gz` source tarball published with every GitHub Release. When a stable tag (`vX.Y.Z`) is pushed, the release workflow automatically builds `resonance-vX.Y.Z-src.tar.gz`, uploads it to the release (and `SHA256SUMS.txt`), and commits the updated `pkgver` and source tarball `sha256sums` across all five `PKGBUILD`s back to `main` (falling back to a pull request if `main` is branch-protected).

Whenever any local companion file (`.service`, `.desktop`, `.sysusers`, `config.toml`) is edited, refresh local sidecar `sha256sums` (preserving the current release tarball hash) in one command:

```bash
./scripts/update-pkgbuild-sums.sh
```

To verify checksums and cross-package consistency without modifying files (also enforced automatically in GitHub Actions):

```bash
./scripts/update-pkgbuild-sums.sh --check
```

You can also install a local Git pre-commit hook so sidecar checksums are refreshed automatically whenever you commit changes under `packaging/arch/`:

```bash
./scripts/update-pkgbuild-sums.sh --install-hook
```

