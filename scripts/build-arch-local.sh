#!/usr/bin/env bash
# Build an Arch Linux package under packaging/arch/<pkg>/ from the local git HEAD.
#
# Useful before a GitHub Release tag is published (or when testing unreleased commits on main)
# without modifying the release PKGBUILDs.
#
# Usage:
#   ./scripts/build-arch-local.sh <package> [makepkg flags...]
#   ./scripts/build-arch-local.sh resonance-server -si
#   ./scripts/build-arch-local.sh resonance-gui -sif
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

usage() {
    cat <<'EOF'
Usage: ./scripts/build-arch-local.sh <package> [makepkg flags...]

Packages:
  resonance
  resonance-server
  resonance-gui
  resonance-bridge
  resonance-rooms

If no makepkg flags are provided, defaults to: -si
EOF
}

if [ "$#" -lt 1 ] || [ "$1" = "-h" ] || [ "$1" = "--help" ]; then
    usage
    exit 0
fi

PKG="$1"
shift

PKG_DIR="$REPO_ROOT/packaging/arch/$PKG"
PKGBUILD="$PKG_DIR/PKGBUILD"
if [ ! -f "$PKGBUILD" ]; then
    echo "error: unknown Arch package '$PKG' (expected $PKGBUILD)" >&2
    usage >&2
    exit 2
fi

PKGVER="$(sed -n 's/^pkgver=//p' "$PKGBUILD" | head -n 1 | tr -d "'\"" )"
if [ -z "$PKGVER" ]; then
    echo "error: failed to read pkgver from $PKGBUILD" >&2
    exit 1
fi

if [ "$#" -eq 0 ]; then
    set -- -si
fi

if ! git -C "$REPO_ROOT" diff --quiet || ! git -C "$REPO_ROOT" diff --cached --quiet; then
    echo "note: working tree has uncommitted changes; git archive packages committed HEAD." >&2
fi

TARBALL="$PKG_DIR/resonance-v${PKGVER}-src.tar.gz"
cleanup() {
    rm -f "$TARBALL"
}
trap cleanup EXIT

rm -rf "$PKG_DIR/src" "$TARBALL"
echo "Archiving HEAD -> packaging/arch/${PKG}/resonance-v${PKGVER}-src.tar.gz (prefix: resonance-${PKGVER}/)"
git -C "$REPO_ROOT" archive \
    --format=tar.gz \
    --prefix="resonance-${PKGVER}/" \
    -o "$TARBALL" \
    HEAD

(
    cd "$PKG_DIR"
    makepkg --skipchecksums "$@"
)
