#!/bin/sh
set -e

PLUGIN_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
REPO="${RESONANCE_REPO:-MatejLach/resonance}"
BIN_DEST="/usr/local/bin/resonance-bridge"
SERVICE_DEST="/etc/systemd/system/resonance-bridge.service"
CONFIG_DIR="/data/configuration/audio_interface/resonance_bridge"

echo "Installing Resonance Bridge (RASP) plugin for Volumio 4..."

# Official Volumio 4 ARM images run 32-bit armhf userspace on 64-bit kernels;
# inspect dpkg userspace architecture first before falling back to getconf/uname.
if command -v dpkg >/dev/null 2>&1; then
  DPKG_ARCH="$(dpkg --print-architecture)"
else
  DPKG_ARCH=""
fi

case "$DPKG_ARCH" in
  armhf)
    BRIDGE_ARCH="linux-armv7"
    ;;
  arm64)
    BRIDGE_ARCH="linux-aarch64"
    ;;
  amd64)
    BRIDGE_ARCH="linux-x86_64"
    ;;
  *)
    UNAME_ARCH="$(uname -m)"
    case "$UNAME_ARCH" in
      armv7l|armv6l)
        BRIDGE_ARCH="linux-armv7"
        ;;
      aarch64|arm64)
        if command -v getconf >/dev/null 2>&1 && [ "$(getconf LONG_BIT)" = "32" ]; then
          BRIDGE_ARCH="linux-armv7"
        else
          BRIDGE_ARCH="linux-aarch64"
        fi
        ;;
      x86_64)
        BRIDGE_ARCH="linux-x86_64"
        ;;
      *)
        echo "Unsupported architecture: dpkg='${DPKG_ARCH}' uname='${UNAME_ARCH}'" >&2
        exit 1
        ;;
    esac
    ;;
esac

echo "Detected userspace target: ${BRIDGE_ARCH}"

BUNDLED_BIN="${PLUGIN_DIR}/bin/resonance-bridge-${BRIDGE_ARCH}"
if [ -f "$BUNDLED_BIN" ]; then
  echo "Installing bundled resonance-bridge binary (${BRIDGE_ARCH})..."
  sudo install -m 0755 "$BUNDLED_BIN" "$BIN_DEST"
else
  VERSION="$(node -p "require('${PLUGIN_DIR}/package.json').version")"
  TAG="${RESONANCE_BRIDGE_TAG:-v${VERSION}}"
  ARCHIVE="resonance-bridge-${TAG}-${BRIDGE_ARCH}.tar.gz"
  BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
  TMPDIR="$(mktemp -d)"
  trap 'rm -rf "$TMPDIR"' EXIT HUP INT TERM

  echo "Downloading ${ARCHIVE} from ${BASE_URL}..."
  curl -fsSL -o "${TMPDIR}/${ARCHIVE}" "${BASE_URL}/${ARCHIVE}"

  echo "Downloading SHA256SUMS.txt from ${BASE_URL}..."
  curl -fsSL -o "${TMPDIR}/SHA256SUMS.txt" "${BASE_URL}/SHA256SUMS.txt"

  awk -v f="$ARCHIVE" '$2 == f { print $1 "  " $2 }' "${TMPDIR}/SHA256SUMS.txt" > "${TMPDIR}/expected.sha256"
  if [ ! -s "${TMPDIR}/expected.sha256" ]; then
    echo "SHA-256 entry for ${ARCHIVE} not found in SHA256SUMS.txt." >&2
    exit 1
  fi

  (cd "$TMPDIR" && sha256sum -c expected.sha256)
  tar -xzf "${TMPDIR}/${ARCHIVE}" -C "$TMPDIR"
  sudo install -m 0755 "${TMPDIR}/resonance-bridge" "$BIN_DEST"
fi

sudo mkdir -p "$CONFIG_DIR"
sudo chown -R volumio:volumio "$CONFIG_DIR"

sudo install -m 0755 "${PLUGIN_DIR}/start-bridge.sh" /usr/local/bin/resonance-bridge-launch
sudo install -m 0644 "${PLUGIN_DIR}/resonance-bridge.service.template" "$SERVICE_DEST"
sudo systemctl daemon-reload

echo "Resonance Bridge installed successfully (managed by Volumio plugin lifecycle)."
echo "plugininstallend"
