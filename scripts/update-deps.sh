#!/usr/bin/env bash
# Update external Rust dependencies across the workspace and standalone WASM plugins,
# then run the test suite and build checks to verify everything still compiles and passes.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

DRY_RUN=0
UPGRADE_MANIFESTS=0
ALLOW_INCOMPATIBLE=0
QUICK=0
SKIP_GUI=0
SKIP_WASM=0
RUN_AUDIT=0

usage() {
    cat <<'EOF'
Usage: ./scripts/update-deps.sh [OPTIONS]

Update external Rust dependencies in the workspace and standalone WASM plugins,
then run build and test verification.

Options:
  --dry-run        Show pending Cargo.lock updates without modifying files or running tests.
  --upgrade        Also bump dependency version requirements in Cargo.toml (requires cargo-edit).
  --incompatible   When used with --upgrade, allow major/SemVer-breaking Cargo.toml upgrades.
  --quick          Run fast unit tests (--lib) and API contract tests instead of full integration tests.
  --skip-gui       Skip resonance-gui build and tests (useful on headless machines without GUI libs).
  --skip-wasm      Skip updating and rebuilding standalone WASM plugins in plugins/*/.
  --audit          Run `cargo audit` after updating (if cargo-audit is installed).
  -h, --help       Show this help message.
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        --upgrade) UPGRADE_MANIFESTS=1 ;;
        --incompatible) ALLOW_INCOMPATIBLE=1 ;;
        --quick) QUICK=1 ;;
        --skip-gui) SKIP_GUI=1 ;;
        --skip-wasm) SKIP_WASM=1 ;;
        --audit) RUN_AUDIT=1 ;;
        -h|--help) usage; exit 0 ;;
        *)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found on PATH" >&2
    exit 1
fi

cd "$REPO_ROOT"

plugin_manifests=()
for manifest in "$REPO_ROOT"/plugins/*/Cargo.toml; do
    [ -f "$manifest" ] && plugin_manifests+=("$manifest")
done

if [ "$DRY_RUN" -eq 1 ]; then
    echo "==> Checking workspace dependency updates (dry run)..."
    cargo update --dry-run

    if [ "$SKIP_WASM" -eq 0 ] && [ "${#plugin_manifests[@]}" -gt 0 ]; then
        for manifest in "${plugin_manifests[@]}"; do
            slug="$(basename "$(dirname "$manifest")")"
            echo ""
            echo "==> Checking plugin '$slug' dependency updates (dry run)..."
            cargo update --manifest-path "$manifest" --dry-run
        done
    fi
    exit 0
fi

on_failure() {
    echo "" >&2
    echo "Dependency verification failed. To revert lockfile changes, run:" >&2
    echo "  git checkout -- Cargo.lock plugins/*/Cargo.lock" >&2
    if [ "$UPGRADE_MANIFESTS" -eq 1 ]; then
        echo "  (and revert any Cargo.toml changes with: git checkout -- Cargo.toml crates/*/Cargo.toml plugins/*/Cargo.toml)" >&2
    fi
}
trap on_failure ERR

if [ "$UPGRADE_MANIFESTS" -eq 1 ]; then
    if ! cargo upgrade --version >/dev/null 2>&1; then
        echo "error: --upgrade requires cargo-edit (install with: cargo install cargo-edit)" >&2
        exit 1
    fi
    upgrade_args=(--workspace)
    if [ "$ALLOW_INCOMPATIBLE" -eq 1 ]; then
        upgrade_args+=(--incompatible allow)
    fi
    echo "==> Upgrading workspace Cargo.toml version requirements..."
    cargo upgrade "${upgrade_args[@]}"

    if [ "$SKIP_WASM" -eq 0 ] && [ "${#plugin_manifests[@]}" -gt 0 ]; then
        for manifest in "${plugin_manifests[@]}"; do
            slug="$(basename "$(dirname "$manifest")")"
            echo "==> Upgrading plugin '$slug' Cargo.toml version requirements..."
            plugin_upgrade_args=(--manifest-path "$manifest")
            if [ "$ALLOW_INCOMPATIBLE" -eq 1 ]; then
                plugin_upgrade_args+=(--incompatible allow)
            fi
            cargo upgrade "${plugin_upgrade_args[@]}"
        done
    fi
fi

echo "==> Updating workspace Cargo.lock..."
cargo update

if [ "$SKIP_WASM" -eq 0 ] && [ "${#plugin_manifests[@]}" -gt 0 ]; then
    for manifest in "${plugin_manifests[@]}"; do
        slug="$(basename "$(dirname "$manifest")")"
        echo "==> Updating plugin '$slug' Cargo.lock..."
        cargo update --manifest-path "$manifest"
    done
fi

if [ "$RUN_AUDIT" -eq 1 ]; then
    if command -v cargo-audit >/dev/null 2>&1 || cargo audit --version >/dev/null 2>&1; then
        echo "==> Running cargo audit..."
        cargo audit
    else
        echo "warning: cargo-audit is not installed (install with: cargo install cargo-audit)" >&2
    fi
fi

if [ "$SKIP_WASM" -eq 0 ] && [ "${#plugin_manifests[@]}" -gt 0 ]; then
    echo ""
    echo "==> Rebuilding standalone Rust WASM plugins..."
    "$REPO_ROOT/scripts/build-wasm-plugins.sh"
fi

echo ""
echo "==> Running workspace tests (excluding GUI)..."
if [ "$QUICK" -eq 1 ]; then
    cargo test --lib --workspace --exclude resonance-gui
    cargo test -p resonance-server --test api_contract
else
    cargo test --workspace --exclude resonance-gui
fi

echo ""
echo "==> Verifying resonance-client doctests..."
cargo test --doc -p resonance-client

if [ "$SKIP_GUI" -eq 0 ]; then
    echo ""
    echo "==> Checking GUI-only client build (--no-default-features)..."
    cargo check -p resonance-gui --no-default-features --tests

    echo "==> Running resonance-gui unit tests..."
    cargo test -p resonance-gui --bins
fi

trap - ERR

echo ""
echo "==> Dependency update and verification succeeded."
if command -v git >/dev/null 2>&1 && git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    echo ""
    git status --short Cargo.toml Cargo.lock crates/*/Cargo.toml plugins/*/Cargo.toml plugins/*/Cargo.lock plugins/*/plugin.wasm 2>/dev/null || true
fi
