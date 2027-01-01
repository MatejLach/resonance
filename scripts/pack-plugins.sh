#!/usr/bin/env bash
# Pack all standalone official plugins in ./plugins/<name>/ into shareable .rplugin archives.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$REPO_ROOT/dist/plugins}"

mkdir -p "$OUT_DIR"

echo "Building resonance-cli..."
cargo build --locked -p resonance-cli --quiet --manifest-path "$REPO_ROOT/Cargo.toml"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
CLI="$TARGET_DIR/debug/resonance-cli"

for dir in "$REPO_ROOT"/plugins/*/; do
    [ -f "$dir/manifest.toml" ] || continue
    slug="$(basename "$dir")"
    out_file="$OUT_DIR/$slug.rplugin"
    "$CLI" plugin pack "$dir" "$out_file"
done

echo "Packed all standalone plugins into: $OUT_DIR"
