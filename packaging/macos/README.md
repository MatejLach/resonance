# macOS Packaging (`.app` + `.dmg`)

Resonance packages its two Apple Silicon desktop deployment modes (`all-in-one` and `gui`) as drag-to-Applications `.dmg` disk images containing a signed `Resonance.app` bundle, while keeping the headless companions (`resonance-server`, `resonance-bridge`, `resonance-rooms`) as `.zip` archives.

## Files

- `AppIcon.icns` — Multi-resolution macOS application icon (16×16 through 1024×1024 Retina PNG chunks) generated from [`assets/icons/resonance-app-icon.svg`](../../assets/icons/resonance-app-icon.svg).
- `package-dmg.sh` — Assembles `Resonance.app` (`Contents/Info.plist` with Local Network / Bonjour discovery metadata, `Contents/MacOS/resonance`, `resonance-cli` in All-in-One mode, `Contents/Resources/AppIcon.icns`), signs the bundle, and builds a compressed UDZO `.dmg` with an `/Applications` symlink.

## Building Locally on macOS (Apple Silicon)

```bash
# All-in-One Desktop (.dmg)
cargo build --release --target aarch64-apple-darwin -p resonance-gui -p resonance-cli
packaging/macos/package-dmg.sh \
  --mode all-in-one \
  --tag v0.1.0 \
  --bin-dir target/aarch64-apple-darwin/release \
  --out-dir release-out

# Remote Desktop Client / GUI-Only (.dmg)
cargo build --release --target aarch64-apple-darwin -p resonance-gui --no-default-features
packaging/macos/package-dmg.sh \
  --mode gui \
  --tag v0.1.0 \
  --bin-dir target/aarch64-apple-darwin/release \
  --out-dir release-out
```

## Signing & Gatekeeper

By default, `package-dmg.sh` applies an ad-hoc signature (`codesign --force --deep --sign -`). Users installing an ad-hoc-signed build on macOS 15+ should clear the download quarantine attribute after dragging `Resonance.app` into `/Applications`:

```bash
xattr -cr /Applications/Resonance.app
```

To sign with an Apple Developer ID certificate, export `APPLE_SIGNING_IDENTITY="Developer ID Application: ..."` before running `package-dmg.sh`.
