#!/usr/bin/env sh
# Official Resonance installer for Linux (x86_64, aarch64) and macOS (Apple Silicon).
# Downloads only official tagged releases from https://github.com/MatejLach/resonance,
# verifies SHA-256 checksums before extracting, and asks for confirmation before installing.
#
# Usage:
#   curl -fsSL https://resonance-player.org/install.sh | sh
#   curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode server
#   curl -fsSL https://resonance-player.org/install.sh | sh -s -- --mode bridge --version v0.1.0
set -eu

REPO="MatejLach/resonance"
API_LATEST_URL="https://api.github.com/repos/${REPO}/releases/latest"
RELEASE_BASE="https://github.com/${REPO}/releases/download"

MODE="${RESONANCE_MODE:-all-in-one}"
VERSION="${RESONANCE_VERSION:-}"
PREFIX="${RESONANCE_PREFIX:-}"
ASSUME_YES=0
DRY_RUN=0

usage() {
    cat <<'EOF'
Resonance Official Installer (Linux & macOS)

Usage:
  install.sh [OPTIONS]

Options:
  --mode <MODE>       Deployment mode to install (default: all-in-one):
                        all-in-one  Desktop app with embedded server + resonance-cli
                        gui         Remote desktop client (GUI-only, local DAC support)
                        server      Headless music server + resonance-cli + config.example.toml
                        bridge      Headless network DAC endpoint (resonance-bridge)
                        rooms       Peer-to-peer collaborative playlist rooms (resonance-rooms)
  --version <TAG>     Install a specific official release tag (e.g. v0.1.0).
                      Defaults to the latest published tagged release.
  --prefix <DIR>      Install prefix (binaries go to <DIR>/bin).
                      Default: ~/.local (or /usr/local when run as root).
  --dry-run           Show the resolved release, URLs, and install paths without downloading.
  -y, --yes           Skip the interactive confirmation prompt (for non-interactive automation).
  -h, --help          Show this help message.
EOF
}

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "required command '$1' not found"
}

fetch_stdout() {
    url="$1"
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location \
            -H "Accept: application/vnd.github+json" \
            -H "User-Agent: resonance-installer" \
            "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget --https-only --secure-protocol=TLSv1_2 -qO - \
            --header="Accept: application/vnd.github+json" \
            --header="User-Agent: resonance-installer" \
            "$url"
    else
        err "neither 'curl' nor 'wget' is installed"
    fi
}

fetch_file() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location \
            --output "$dest" \
            "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget --https-only --secure-protocol=TLSv1_2 -qO "$dest" "$url"
    else
        err "neither 'curl' nor 'wget' is installed"
    fi
}

compute_sha256() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
    else
        err "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
    fi
}

validate_tag() {
    case "$1" in
        v[0-9]*)
            if ! printf '%s\n' "$1" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
                err "invalid release tag '$1' (expected semantic version tag like v0.1.0)"
            fi
            ;;
        *)
            err "invalid release tag '$1' (must start with 'v', e.g. v0.1.0)"
            ;;
    esac
}

resolve_latest_tag() {
    json="$(fetch_stdout "$API_LATEST_URL")" \
        || err "failed to query latest official release from GitHub (${API_LATEST_URL}); pass --version vX.Y.Z explicitly or check your network"
    tag="$(printf '%s' "$json" | tr '\n' ' ' | grep -Eo '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n 1 | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    if [ -z "$tag" ]; then
        err "could not determine an official tagged release from GitHub (no published release found yet)"
    fi
    validate_tag "$tag"
    printf '%s' "$tag"
}

detect_platform() {
    os_raw="$(uname -s)"
    arch_raw="$(uname -m)"

    case "$os_raw" in
        Linux) PLATFORM_OS="linux" ;;
        Darwin) PLATFORM_OS="macos" ;;
        *) err "unsupported operating system '$os_raw' (use install.ps1 on Windows)" ;;
    esac

    # Detect 32-bit armhf userspace even when booted under a 64-bit aarch64 kernel (e.g. Raspberry Pi OS 32-bit / Volumio).
    userspace_arch=""
    if [ "$PLATFORM_OS" = "linux" ]; then
        if command -v dpkg >/dev/null 2>&1; then
            userspace_arch="$(dpkg --print-architecture 2>/dev/null || true)"
        elif command -v getconf >/dev/null 2>&1 && [ "$(getconf LONG_BIT 2>/dev/null || echo 64)" = "32" ]; then
            case "$arch_raw" in
                aarch64|arm64|armv7*|armhf) userspace_arch="armhf" ;;
            esac
        fi
    fi

    if [ "$userspace_arch" = "armhf" ]; then
        PLATFORM_ARCH="armv7"
    else
        case "$arch_raw" in
            x86_64|amd64) PLATFORM_ARCH="x86_64" ;;
            aarch64|arm64) PLATFORM_ARCH="aarch64" ;;
            armv7*|armhf) PLATFORM_ARCH="armv7" ;;
            *) err "unsupported CPU architecture '$arch_raw' (supported: x86_64, aarch64, or armv7 for --mode bridge)" ;;
        esac
    fi

    if [ "$PLATFORM_OS" = "linux" ] && [ "$PLATFORM_ARCH" = "armv7" ] && [ "$MODE" != "bridge" ]; then
        err "official Linux armv7 (32-bit ARM) binaries are published for --mode bridge only; use a 64-bit OS for other modes"
    fi

    if [ "$PLATFORM_OS" = "macos" ] && [ "$PLATFORM_ARCH" != "aarch64" ]; then
        err "official macOS binaries are built for Apple Silicon (aarch64) only; Intel Macs can compile from source: https://github.com/${REPO}#building-from-source"
    fi

    PLATFORM_SUFFIX="${PLATFORM_OS}-${PLATFORM_ARCH}"
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --mode)
            [ "$#" -ge 2 ] || err "--mode requires a value"
            MODE="$2"
            shift 2
            ;;
        --mode=*)
            MODE="${1#--mode=}"
            shift
            ;;
        --version)
            [ "$#" -ge 2 ] || err "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
            shift
            ;;
        --prefix)
            [ "$#" -ge 2 ] || err "--prefix requires a value"
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX="${1#--prefix=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -y|--yes)
            ASSUME_YES=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            err "unknown option '$1' (run with --help for usage)"
            ;;
    esac
done

case "$MODE" in
    all-in-one|resonance)
        MODE="all-in-one"
        ARCHIVE_PREFIX="resonance"
        MODE_LABEL="All-in-One Desktop (embedded server + CLI)"
        BIN_FILES="resonance resonance-cli"
        DOC_FILES="LICENSE README.md"
        HAS_CONFIG_EXAMPLE=0
        ;;
    gui|remote-gui|resonance-gui)
        MODE="gui"
        ARCHIVE_PREFIX="resonance-gui"
        MODE_LABEL="Remote Desktop Client (GUI-only, local DAC support)"
        BIN_FILES="resonance"
        DOC_FILES="LICENSE README.md"
        HAS_CONFIG_EXAMPLE=0
        ;;
    server|headless-server|resonance-server)
        MODE="server"
        ARCHIVE_PREFIX="resonance-server"
        MODE_LABEL="Headless Music Server + CLI"
        BIN_FILES="resonance-server resonance-cli"
        DOC_FILES="LICENSE README.md"
        HAS_CONFIG_EXAMPLE=1
        ;;
    bridge|resonance-bridge)
        MODE="bridge"
        ARCHIVE_PREFIX="resonance-bridge"
        MODE_LABEL="Network DAC Bridge"
        BIN_FILES="resonance-bridge"
        DOC_FILES="LICENSE"
        HAS_CONFIG_EXAMPLE=0
        ;;
    rooms|resonance-rooms)
        MODE="rooms"
        ARCHIVE_PREFIX="resonance-rooms"
        MODE_LABEL="Collaborative Playlist Rooms Companion"
        BIN_FILES="resonance-rooms"
        DOC_FILES="LICENSE ROOMS.md"
        HAS_CONFIG_EXAMPLE=0
        ;;
    *)
        err "unknown mode '$MODE' (expected: all-in-one, gui, server, bridge, or rooms)"
        ;;
esac

need_cmd awk
need_cmd grep
need_cmd sed
need_cmd install
need_cmd mktemp

detect_platform

IS_MACOS_APP=0
if [ "$PLATFORM_OS" = "macos" ]; then
    case "$MODE" in
        all-in-one|gui)
            IS_MACOS_APP=1
            ARCHIVE_EXT="dmg"
            need_cmd hdiutil
            ;;
        *)
            ARCHIVE_EXT="zip"
            need_cmd unzip
            ;;
    esac
else
    ARCHIVE_EXT="tar.gz"
    need_cmd tar
fi

if [ -n "$VERSION" ]; then
    validate_tag "$VERSION"
    TAG="$VERSION"
else
    TAG="$(resolve_latest_tag)"
fi

ARCHIVE_NAME="${ARCHIVE_PREFIX}-${TAG}-${PLATFORM_SUFFIX}.${ARCHIVE_EXT}"
ARCHIVE_URL="${RELEASE_BASE}/${TAG}/${ARCHIVE_NAME}"
CHECKSUMS_URL="${RELEASE_BASE}/${TAG}/SHA256SUMS.txt"

IS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
    IS_ROOT=1
fi

if [ "$IS_ROOT" -eq 1 ]; then
    APP_DIR="/Applications"
else
    APP_DIR="${HOME}/Applications"
fi

if [ "$PLATFORM_OS" = "macos" ]; then
    USER_CONFIG_DIR="${HOME}/Library/Application Support/resonance"
else
    USER_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/resonance"
fi

if [ -n "$PREFIX" ]; then
    BIN_DIR="${PREFIX}/bin"
    DOC_DIR="${PREFIX}/share/doc/${ARCHIVE_PREFIX}"
    if [ "$IS_ROOT" -eq 1 ] && [ "$MODE" = "server" ]; then
        CONFIG_DIR="/etc/resonance"
    else
        CONFIG_DIR="${USER_CONFIG_DIR}"
    fi
elif [ "$IS_ROOT" -eq 1 ]; then
    BIN_DIR="/usr/local/bin"
    DOC_DIR="/usr/local/share/doc/${ARCHIVE_PREFIX}"
    CONFIG_DIR="/etc/resonance"
else
    BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
    DOC_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/resonance/doc/${ARCHIVE_PREFIX}"
    CONFIG_DIR="${USER_CONFIG_DIR}"
fi

say ""
say "Resonance Installation Plan"
say "---------------------------"
say "  Mode:        ${MODE_LABEL}"
say "  Release:     ${TAG} (official tagged GitHub release)"
say "  Platform:    ${PLATFORM_OS} (${PLATFORM_ARCH})"
say "  Archive:     ${ARCHIVE_URL}"
say "  Checksums:   ${CHECKSUMS_URL}"
if [ "$IS_MACOS_APP" -eq 1 ]; then
    say "  App bundle:  ${APP_DIR}/Resonance.app"
    say "  CLI links:   ${BIN_DIR}"
else
    say "  Binaries:    ${BIN_DIR}"
fi
for bin in $BIN_FILES; do
    say "                 - ${BIN_DIR}/${bin}"
done
if [ "$HAS_CONFIG_EXAMPLE" -eq 1 ]; then
    say "  Config ref:  ${CONFIG_DIR}/config.example.toml (existing config.toml will NOT be overwritten)"
fi
say "  Docs:        ${DOC_DIR}"
say ""

if [ "$DRY_RUN" -eq 1 ]; then
    say "Dry run complete. No files were downloaded or modified."
    exit 0
fi

if [ "$ASSUME_YES" -ne 1 ]; then
    if ( : </dev/tty ) 2>/dev/null; then
        printf 'Proceed with installation? [y/N]: ' >/dev/tty
        IFS= read -r answer </dev/tty || answer=""
    elif [ -t 0 ]; then
        printf 'Proceed with installation? [y/N]: '
        IFS= read -r answer || answer=""
    else
        err "cannot prompt for confirmation in a non-interactive shell; re-run interactively or pass --yes"
    fi

    case "$answer" in
        y|Y|yes|YES|Yes) ;;
        *)
            say "Installation cancelled. No files were downloaded or modified."
            exit 0
            ;;
    esac
fi

umask 077
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/resonance-install.XXXXXX")"
MOUNT_DIR=""
cleanup() {
    if [ -n "$MOUNT_DIR" ] && [ -d "$MOUNT_DIR" ]; then
        hdiutil detach "$MOUNT_DIR" -quiet >/dev/null 2>&1 || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

ARCHIVE_PATH="${TMP_DIR}/${ARCHIVE_NAME}"
CHECKSUMS_PATH="${TMP_DIR}/SHA256SUMS.txt"
EXTRACT_DIR="${TMP_DIR}/extract"
mkdir -p "$EXTRACT_DIR"

say "==> Downloading ${ARCHIVE_NAME}..."
fetch_file "$ARCHIVE_URL" "$ARCHIVE_PATH"

say "==> Downloading SHA256SUMS.txt..."
fetch_file "$CHECKSUMS_URL" "$CHECKSUMS_PATH"

say "==> Verifying SHA-256 checksum..."
EXPECTED_SUM="$(
    awk -v target="$ARCHIVE_NAME" '
        {
            file = $2
            sub(/^\*/, "", file)
            sub(/^\.\//, "", file)
            if (file == target) {
                print tolower($1)
                exit
            }
        }
    ' "$CHECKSUMS_PATH"
)"

if [ -z "$EXPECTED_SUM" ] || ! printf '%s\n' "$EXPECTED_SUM" | grep -Eq '^[0-9a-f]{64}$'; then
    err "no valid SHA-256 entry for '${ARCHIVE_NAME}' found in SHA256SUMS.txt; refusing to install"
fi

ACTUAL_SUM="$(compute_sha256 "$ARCHIVE_PATH")"
if [ "$ACTUAL_SUM" != "$EXPECTED_SUM" ]; then
    err "SHA-256 checksum mismatch for ${ARCHIVE_NAME} (expected ${EXPECTED_SUM}, got ${ACTUAL_SUM}); refusing to install"
fi
say "    SHA-256 verified (${ACTUAL_SUM})."

umask 022
mkdir -p "$BIN_DIR" "$DOC_DIR"

if [ "$IS_MACOS_APP" -eq 1 ]; then
    MOUNT_DIR="${TMP_DIR}/mnt"
    mkdir -p "$MOUNT_DIR" "$APP_DIR"
    say "==> Mounting ${ARCHIVE_NAME}..."
    hdiutil attach "$ARCHIVE_PATH" -nobrowse -readonly -mountpoint "$MOUNT_DIR" -quiet
    [ -d "${MOUNT_DIR}/Resonance.app" ] || err "expected Resonance.app missing from disk image"
    for bin in $BIN_FILES; do
        [ -f "${MOUNT_DIR}/Resonance.app/Contents/MacOS/${bin}" ] || err "expected binary '${bin}' missing from Resonance.app"
    done
    rm -rf "${APP_DIR}/Resonance.app"
    cp -R "${MOUNT_DIR}/Resonance.app" "${APP_DIR}/Resonance.app"
    for bin in $BIN_FILES; do
        ln -sf "${APP_DIR}/Resonance.app/Contents/MacOS/${bin}" "${BIN_DIR}/${bin}"
    done
    for doc in $DOC_FILES; do
        src="${APP_DIR}/Resonance.app/Contents/Resources/${doc}"
        if [ -f "$src" ]; then
            install -m 0644 "$src" "${DOC_DIR}/${doc}"
        fi
    done
    hdiutil detach "$MOUNT_DIR" -quiet
    MOUNT_DIR=""
else
    # Reject path traversal or absolute paths inside the archive before extracting
    if [ "$ARCHIVE_EXT" = "zip" ]; then
        if unzip -Z1 "$ARCHIVE_PATH" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
            err "archive contains unsafe path entries; refusing to extract"
        fi
        unzip -q "$ARCHIVE_PATH" -d "$EXTRACT_DIR"
    else
        if tar -tzf "$ARCHIVE_PATH" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
            err "archive contains unsafe path entries; refusing to extract"
        fi
        tar -xzf "$ARCHIVE_PATH" -C "$EXTRACT_DIR"
    fi

    for bin in $BIN_FILES; do
        src="${EXTRACT_DIR}/${bin}"
        [ -f "$src" ] || err "expected binary '${bin}' missing from archive"
        install -m 0755 "$src" "${BIN_DIR}/${bin}"
    done

    for doc in $DOC_FILES; do
        src="${EXTRACT_DIR}/${doc}"
        if [ -f "$src" ]; then
            install -m 0644 "$src" "${DOC_DIR}/${doc}"
        fi
    done

    if [ "$HAS_CONFIG_EXAMPLE" -eq 1 ] && [ -f "${EXTRACT_DIR}/config.example.toml" ]; then
        mkdir -p "$CONFIG_DIR"
        install -m 0644 "${EXTRACT_DIR}/config.example.toml" "${CONFIG_DIR}/config.example.toml"
    fi
fi

say ""
say "Resonance ${TAG} (${MODE}) installed successfully."

case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *)
        say ""
        say "Note: ${BIN_DIR} is not currently in your PATH. Add it to your shell profile:"
        say "  export PATH=\"${BIN_DIR}:\$PATH\""
        ;;
esac

say ""
say "Next steps:"
case "$MODE" in
    all-in-one)
        if [ "$IS_MACOS_APP" -eq 1 ]; then
            say "  open \"${APP_DIR}/Resonance.app\""
        fi
        say "  resonance --music-dir /path/to/music"
        ;;
    gui)
        if [ "$IS_MACOS_APP" -eq 1 ]; then
            say "  open \"${APP_DIR}/Resonance.app\""
        fi
        say "  resonance --connect http://<server-ip>:8765"
        ;;
    server)
        if [ ! -f "${CONFIG_DIR}/config.toml" ]; then
            say "  cp \"${CONFIG_DIR}/config.example.toml\" \"${CONFIG_DIR}/config.toml\""
        fi
        say "  resonance-server --config \"${CONFIG_DIR}/config.toml\""
        ;;
    bridge)
        say "  resonance-bridge --name \"Living Room DAC\" --port 8766"
        ;;
    rooms)
        say "  resonance-rooms serve --server http://127.0.0.1:8765 --name \"Your Name\""
        ;;
esac

if [ "$PLATFORM_OS" = "linux" ] && [ "$MODE" != "rooms" ]; then
    say ""
    say "Linux ALSA tip: for direct bit-perfect hardware DAC output, ensure your user is in the 'audio' group."
elif [ "$IS_MACOS_APP" -eq 1 ]; then
    say ""
    say "macOS note: if Gatekeeper flags an ad-hoc-signed app on first launch, clear quarantine with:"
    say "  xattr -cr \"${APP_DIR}/Resonance.app\""
elif [ "$PLATFORM_OS" = "macos" ]; then
    say ""
    say "macOS note: if Gatekeeper flags an unsigned binary on first run, clear quarantine with:"
    say "  xattr -d com.apple.quarantine \"${BIN_DIR}/$(printf '%s' "$BIN_FILES" | awk '{print $1}')\""
fi

say ""
say "Documentation: https://resonance-player.org/docs/#installation"
