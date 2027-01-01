#!/usr/bin/env bash
# Package the Volumio 4 (Debian Bookworm) Resonance Bridge plugin into a self-contained ZIP archive.
#
# Usage:
#   scripts/pack-volumio-plugin.sh <tag> <output-dir> [binaries-dir]
#
# When [binaries-dir] is provided, any files matching:
#   resonance-bridge-linux-armv7
#   resonance-bridge-linux-aarch64
#   resonance-bridge-linux-x86_64
# (or matching tarballs resonance-bridge-<tag>-linux-*.tar.gz) are bundled under bin/
# inside the plugin archive so offline Volumio installs work without GitHub downloads.
set -euo pipefail

TAG="${1:-}"
OUT_DIR="${2:-}"
BIN_DIR="${3:-}"

if [ -z "$TAG" ] || [ -z "$OUT_DIR" ]; then
  echo "Usage: $0 <tag> <output-dir> [binaries-or-artifacts-dir]" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SRC_DIR="${REPO_ROOT}/packaging/volumio-resonance-bridge"
VER="${TAG#v}"

mkdir -p "$OUT_DIR"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cp -R "${SRC_DIR}/." "${WORK}/"
chmod +x "${WORK}/install.sh" "${WORK}/uninstall.sh" "${WORK}/start-bridge.sh"

# Stamp the release version into package.json and package-lock.json when tagging a semver release.
if printf '%s\n' "$VER" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+'; then
  node -e '
    const fs = require("fs");
    const ver = process.argv[2];
    const pkgPath = process.argv[1];
    const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
    pkg.version = ver;
    fs.writeFileSync(pkgPath, JSON.stringify(pkg, null, 2) + "\n");
    const lockPath = pkgPath.replace(/package\.json$/, "package-lock.json");
    if (fs.existsSync(lockPath)) {
      const lock = JSON.parse(fs.readFileSync(lockPath, "utf8"));
      lock.version = ver;
      if (lock.packages && lock.packages[""]) {
        lock.packages[""].version = ver;
      }
      fs.writeFileSync(lockPath, JSON.stringify(lock, null, 2) + "\n");
    }
  ' "${WORK}/package.json" "$VER"
fi

if [ -n "$BIN_DIR" ] && [ -d "$BIN_DIR" ]; then
  mkdir -p "${WORK}/bin"
  for arch in linux-armv7 linux-aarch64 linux-x86_64; do
    if [ -f "${BIN_DIR}/resonance-bridge-${arch}" ]; then
      cp "${BIN_DIR}/resonance-bridge-${arch}" "${WORK}/bin/resonance-bridge-${arch}"
      chmod 0755 "${WORK}/bin/resonance-bridge-${arch}"
    elif [ -f "${BIN_DIR}/resonance-bridge-${TAG}-${arch}.tar.gz" ]; then
      EX="$(mktemp -d)"
      tar -xzf "${BIN_DIR}/resonance-bridge-${TAG}-${arch}.tar.gz" -C "$EX"
      if [ -f "${EX}/resonance-bridge" ]; then
        cp "${EX}/resonance-bridge" "${WORK}/bin/resonance-bridge-${arch}"
        chmod 0755 "${WORK}/bin/resonance-bridge-${arch}"
      fi
      rm -rf "$EX"
    fi
  done
  rmdir "${WORK}/bin" 2>/dev/null || true
fi

OUT_ABS="$(cd "$OUT_DIR" && pwd)"
OUT_ZIP="${OUT_ABS}/volumio-resonance-bridge-${TAG}.zip"
LATEST_ZIP="${OUT_ABS}/volumio-resonance-bridge.zip"
rm -f "$OUT_ZIP" "$LATEST_ZIP"
(cd "$WORK" && zip -q -r "$OUT_ZIP" .)
cp "$OUT_ZIP" "$LATEST_ZIP"
echo "Packaged Volumio plugin: ${OUT_ZIP} (+ ${LATEST_ZIP})"
