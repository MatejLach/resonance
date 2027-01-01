# Windows Packaging & WinGet Manifests

Resonance ships two packaging formats on Windows (`x86_64`):

- **Desktop Modes (Inno Setup `.exe` installers)**:
  - `resonance-v<version>-windows-x86_64-setup.exe` — All-in-One Desktop (`resonance.exe` + `resonance-cli.exe`)
  - `resonance-gui-v<version>-windows-x86_64-setup.exe` — Remote Desktop Client (`resonance.exe`, GUI-only with local DAC output)
  - Includes Resonance multi-resolution icon (`resonance.ico`), DPI-aware branded wizard graphics, mandatory GNU AGPL-3.0-or-later license acceptance (`LICENSE`), Start Menu shortcut, optional Desktop shortcut, optional `PATH` registration, and per-user or all-users install scope (WinGet compatible).
- **Headless Companions (Portable `.zip` archives)**:
  - `resonance-server-v<version>-windows-x86_64.zip` (`resonance-server.exe` + `resonance-cli.exe` + `config.example.toml`)
  - `resonance-bridge-v<version>-windows-x86_64.zip` (`resonance-bridge.exe`)
  - `resonance-rooms-v<version>-windows-x86_64.zip` (`resonance-rooms.exe`)
  - Binaries sit directly at the root of each `.zip` so WinGet portable manifests (`InstallerType: zip`, `NestedInstallerType: portable`) keep constant relative paths across every release.

## Regenerating Branding Assets

From a Linux/macOS host with `rsvg-convert` and Python 3:

```bash
python3 scripts/generate-windows-branding.py
```

This regenerates `resonance.ico` and the 100% / 150% / 200% DPI Inno Setup `.bmp` assets directly from `assets/icons/resonance-app-icon.svg` and `assets/readme/resonance-wordmark-stacked-dark.svg`.

## Building the Installers Locally (Windows)

Install [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`), build the release binaries, and compile:

```powershell
cargo build --release --target x86_64-pc-windows-msvc -p resonance-gui -p resonance-cli
iscc /DMode=all-in-one /DAppVersion=0.1.0 /DAppNumericVersion=0.1.0.0 `
     /DBinDir=..\..\target\x86_64-pc-windows-msvc\release `
     /DOutputDir=..\..\release-out `
     /DOutputBaseFilename=resonance-v0.1.0-windows-x86_64-setup `
     packaging\windows\resonance.iss

cargo build --release --target x86_64-pc-windows-msvc -p resonance-gui --no-default-features
iscc /DMode=gui /DAppVersion=0.1.0 /DAppNumericVersion=0.1.0.0 `
     /DBinDir=..\..\target\x86_64-pc-windows-msvc\release `
     /DOutputDir=..\..\release-out `
     /DOutputBaseFilename=resonance-gui-v0.1.0-windows-x86_64-setup `
     packaging\windows\resonance.iss
```

## Generating & Submitting WinGet Manifests

Every tagged release in `.github/workflows/release.yml` automatically generates ready-to-submit WinGet 1.10.0 multi-file manifests via:

```bash
node scripts/generate-winget-manifests.mjs <release-manifest.json> <output-dir>
```

This produces manifests for all five Windows packages:
- `MatejLach.Resonance` (`InstallerType: inno`, user & machine scope)
- `MatejLach.Resonance.GUI` (`InstallerType: inno`, user & machine scope)
- `MatejLach.Resonance.Server` (`InstallerType: zip`, `NestedInstallerType: portable`)
- `MatejLach.Resonance.Bridge` (`InstallerType: zip`, `NestedInstallerType: portable`)
- `MatejLach.Resonance.Rooms` (`InstallerType: zip`, `NestedInstallerType: portable`)

On Windows, validate and test locally before opening a PR to `microsoft/winget-pkgs`:

```powershell
winget validate --manifest .\winget-manifests\manifests\m\MatejLach\Resonance\0.1.0
winget settings --enable LocalManifestFiles
winget install --manifest .\winget-manifests\manifests\m\MatejLach\Resonance\0.1.0
```
