#!/usr/bin/env bash
# Builds a macOS Resonance.app bundle and compressed UDZO .dmg disk image
# for either the all-in-one desktop build or the GUI-only remote client.
#
# Usage:
#   packaging/macos/package-dmg.sh \
#     --mode all-in-one \
#     --tag v0.1.0 \
#     --bin-dir target/aarch64-apple-darwin/release \
#     --out-dir release-out
set -euo pipefail

MODE=""
TAG=""
BIN_DIR=""
OUT_DIR=""
SUFFIX="macos-aarch64"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --mode)
      MODE="$2"
      shift 2
      ;;
    --tag)
      TAG="$2"
      shift 2
      ;;
    --bin-dir)
      BIN_DIR="$2"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --suffix)
      SUFFIX="$2"
      shift 2
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      exit 1
      ;;
  esac
done

if [ -z "$MODE" ] || [ -z "$TAG" ] || [ -z "$BIN_DIR" ] || [ -z "$OUT_DIR" ]; then
  echo "usage: $0 --mode <all-in-one|gui> --tag <vX.Y.Z> --bin-dir <dir> --out-dir <dir> [--suffix macos-aarch64]" >&2
  exit 1
fi

case "$MODE" in
  all-in-one)
    ARCHIVE_PREFIX="resonance"
    VOL_NAME="Resonance ${TAG}"
    BUNDLE_DESC="All-in-One audiophile music player, server, and library manager"
    INCLUDE_CLI=1
    ;;
  gui)
    ARCHIVE_PREFIX="resonance-gui"
    VOL_NAME="Resonance Remote ${TAG}"
    BUNDLE_DESC="Remote desktop client for Resonance music servers"
    INCLUDE_CLI=0
    ;;
  *)
    echo "error: unsupported mode '$MODE' (expected: all-in-one or gui)" >&2
    exit 1
    ;;
esac

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
ICON_PATH="${SCRIPT_DIR}/AppIcon.icns"

[ -f "${BIN_DIR}/resonance" ] || { echo "error: missing ${BIN_DIR}/resonance" >&2; exit 1; }
[ -f "${ICON_PATH}" ] || { echo "error: missing ${ICON_PATH}" >&2; exit 1; }
if [ "$INCLUDE_CLI" -eq 1 ]; then
  [ -f "${BIN_DIR}/resonance-cli" ] || { echo "error: missing ${BIN_DIR}/resonance-cli" >&2; exit 1; }
fi

SHORT_VERSION="${TAG#v}"
BUNDLE_VERSION="${SHORT_VERSION%%-*}"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/resonance-dmg.XXXXXX")"
cleanup() {
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT INT TERM

DMG_STAGE="${WORK_DIR}/dmg-root"
APP_DIR="${DMG_STAGE}/Resonance.app"
CONTENTS_DIR="${APP_DIR}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

mkdir -p "$MACOS_DIR" "$RESOURCES_DIR" "$OUT_DIR"

install -m 0755 "${BIN_DIR}/resonance" "${MACOS_DIR}/resonance"
if [ "$INCLUDE_CLI" -eq 1 ]; then
  install -m 0755 "${BIN_DIR}/resonance-cli" "${MACOS_DIR}/resonance-cli"
fi

install -m 0644 "${ICON_PATH}" "${RESOURCES_DIR}/AppIcon.icns"
install -m 0644 "${REPO_ROOT}/LICENSE" "${RESOURCES_DIR}/LICENSE"
install -m 0644 "${REPO_ROOT}/README.md" "${RESOURCES_DIR}/README.md"

cat > "${CONTENTS_DIR}/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Resonance</string>
  <key>CFBundleExecutable</key>
  <string>resonance</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>org.resonance-player.Resonance</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Resonance</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${SHORT_VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${BUNDLE_VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.music</string>
  <key>LSMinimumSystemVersion</key>
  <string>15.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
  <key>NSHumanReadableCopyright</key>
  <string>Copyright © Matej Ľach &amp; contributors. Licensed under AGPL-3.0-or-later.</string>
  <key>NSLocalNetworkUsageDescription</key>
  <string>Resonance discovers and streams bit-perfect audio to local network servers, Resonance Bridge endpoints, and network streamers on your LAN.</string>
  <key>NSBonjourServices</key>
  <array>
    <string>_resonance-bridge._tcp</string>
    <string>_mpd._tcp</string>
    <string>_volumio._tcp</string>
    <string>_volumio5._tcp</string>
    <string>_googlecast._tcp</string>
    <string>_airplay._tcp</string>
    <string>_raop._tcp</string>
    <string>_http._tcp</string>
  </array>
  <key>ResonanceDeploymentMode</key>
  <string>${MODE}</string>
  <key>ResonanceDescription</key>
  <string>${BUNDLE_DESC}</string>
</dict>
</plist>
EOF

# Sign the .app bundle (uses Developer ID if APPLE_SIGNING_IDENTITY is configured, otherwise ad-hoc).
if command -v codesign >/dev/null 2>&1; then
  if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
    codesign --force --deep --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$APP_DIR"
  else
    codesign --force --deep --sign - "$APP_DIR"
  fi
fi

# Drag-to-Applications layout inside the DMG volume
ln -s /Applications "${DMG_STAGE}/Applications"
install -m 0644 "${REPO_ROOT}/LICENSE" "${DMG_STAGE}/LICENSE.txt"
install -m 0644 "${ICON_PATH}" "${DMG_STAGE}/.VolumeIcon.icns"

OUT_DMG="${OUT_DIR}/${ARCHIVE_PREFIX}-${TAG}-${SUFFIX}.dmg"
rm -f "$OUT_DMG"

hdiutil create \
  -volname "$VOL_NAME" \
  -srcfolder "$DMG_STAGE" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "$OUT_DMG"

echo "Built macOS DMG: ${OUT_DMG}"
