#!/usr/bin/env bash
# Compile all standalone Rust WebAssembly plugins in ./plugins/<name>/ into ./plugins/<name>/plugin.wasm.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if ! rustup target list --installed | grep -qx "wasm32-unknown-unknown"; then
    echo "Installing Rust target wasm32-unknown-unknown..."
    rustup target add wasm32-unknown-unknown
fi

built=0
for dir in "$REPO_ROOT"/plugins/*/; do
    [ -f "$dir/Cargo.toml" ] || continue
    slug="$(basename "$dir")"
    echo "Building WASM plugin: plugins/$slug ..."
    cargo build \
        --locked \
        --manifest-path "$dir/Cargo.toml" \
        --target wasm32-unknown-unknown \
        --release

    crate_name="$(sed -n 's/^name = "\(.*\)"/\1/p' "$dir/Cargo.toml" | head -n 1 | tr '-' '_')"
    wasm_src="$dir/target/wasm32-unknown-unknown/release/${crate_name}.wasm"
    if [ ! -f "$wasm_src" ]; then
        echo "error: expected compiled wasm module at $wasm_src" >&2
        exit 1
    fi

    cp "$wasm_src" "$dir/plugin.wasm"
    size="$(du -h "$dir/plugin.wasm" | cut -f1)"
    echo "  -> plugins/$slug/plugin.wasm ($size)"
    built=$((built + 1))
done

echo "Compiled $built Rust WASM plugin(s)."
