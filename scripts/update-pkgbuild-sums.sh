#!/usr/bin/env bash
# Update or verify pkgver and sha256sums in all packaging/arch/*/PKGBUILD files.
#
# Usage:
#   ./scripts/update-pkgbuild-sums.sh                                      # Refresh local sidecar sums (preserves source tarball SHA-256)
#   ./scripts/update-pkgbuild-sums.sh --pkgver 0.1.0 --src-sha256 <sha256> # Bump pkgver + source tarball SHA-256 (used by release.yml)
#   ./scripts/update-pkgbuild-sums.sh --check [--require-src-sha]          # Verify sums and consistency without modifying files
#   ./scripts/update-pkgbuild-sums.sh --install-hook                       # Install git pre-commit hook
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE="update"
NEW_PKGVER=""
NEW_SRC_SHA256=""
REQUIRE_SRC_SHA=0

usage() {
    cat <<'EOF'
Usage: ./scripts/update-pkgbuild-sums.sh [OPTIONS]

Options:
  --pkgver <X.Y.Z>        Update pkgver across all Arch PKGBUILDs (resets pkgrel=1 when pkgver changes).
  --src-sha256 <SHA256>   Set the 64-char hex SHA-256 for the remote release source tarball.
  --check                 Verify all PKGBUILD sha256sums, install= targets, and cross-package consistency.
  --require-src-sha       With --check, fail if any HTTP/HTTPS tarball source still uses SKIP.
  --install-hook          Install a git pre-commit hook to keep local sidecar sums fresh on commit.
  -h, --help              Show this help message.
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --check)
            MODE="check"
            shift
            ;;
        --require-src-sha)
            REQUIRE_SRC_SHA=1
            shift
            ;;
        --pkgver)
            [ "$#" -ge 2 ] || { echo "error: --pkgver requires a value" >&2; exit 2; }
            NEW_PKGVER="${2#v}"
            shift 2
            ;;
        --src-sha256)
            [ "$#" -ge 2 ] || { echo "error: --src-sha256 requires a value" >&2; exit 2; }
            NEW_SRC_SHA256="$(printf '%s' "$2" | tr 'A-F' 'a-f')"
            shift 2
            ;;
        --install-hook)
            MODE="install-hook"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -n "$NEW_PKGVER" ] && ! printf '%s\n' "$NEW_PKGVER" | grep -Eq '^[0-9]+(\.[0-9]+)*$'; then
    echo "error: invalid Arch pkgver '$NEW_PKGVER' (expected dot-separated numeric version like 0.1.0)" >&2
    exit 2
fi

if [ -n "$NEW_SRC_SHA256" ] && ! printf '%s\n' "$NEW_SRC_SHA256" | grep -Eq '^[0-9a-f]{64}$'; then
    echo "error: invalid --src-sha256 '$NEW_SRC_SHA256' (expected 64 hex characters)" >&2
    exit 2
fi

if [ "$MODE" = "install-hook" ]; then
    HOOK_DIR="$(git -C "$REPO_ROOT" rev-parse --git-path hooks)"
    HOOK_FILE="$HOOK_DIR/pre-commit"
    MARKER="# resonance-pkgbuild-sums-hook"

    mkdir -p "$HOOK_DIR"
    if [ -f "$HOOK_FILE" ]; then
        if grep -q "$MARKER" "$HOOK_FILE"; then
            echo "Git pre-commit hook already installed at $HOOK_FILE"
            exit 0
        fi
        printf '\n' >> "$HOOK_FILE"
    else
        printf '#!/usr/bin/env bash\nset -euo pipefail\n\n' > "$HOOK_FILE"
    fi

    cat >> "$HOOK_FILE" <<'EOF'
# resonance-pkgbuild-sums-hook
if git diff --cached --name-only | grep -q '^packaging/arch/'; then
    ./scripts/update-pkgbuild-sums.sh
    git add packaging/arch/*/PKGBUILD
fi
EOF
    chmod +x "$HOOK_FILE"
    echo "Installed PKGBUILD checksum pre-commit hook in $HOOK_FILE"
    exit 0
fi

sha256_file() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        echo "error: neither sha256sum nor shasum found" >&2
        exit 1
    fi
}

is_vcs_source() {
    case "$1" in
        *"::git+"*|"git+"*|*"::hg+"*|"hg+"*|*"::svn+"*|"svn+"*|*"::bzr+"*|"bzr+"*) return 0 ;;
        *) return 1 ;;
    esac
}

is_remote_archive() {
    case "$1" in
        *"://"* ) ! is_vcs_source "$1" ;;
        *) return 1 ;;
    esac
}

is_valid_sha256() {
    printf '%s\n' "$1" | grep -Eq '^[0-9a-f]{64}$'
}

stale=0
updated=0
checked=0
expected_pkgver=""
expected_remote_sha=""

for pkgbuild in "$REPO_ROOT"/packaging/arch/*/PKGBUILD; do
    [ -f "$pkgbuild" ] || continue
    dir="$(dirname "$pkgbuild")"
    rel="${pkgbuild#"$REPO_ROOT"/}"
    checked=$((checked + 1))

    # Verify optional install=<file> target exists next to PKGBUILD
    install_file="$(sed -n "s/^install=['\"]*\([^'\"]*\)['\"]*/\1/p" "$pkgbuild" | head -n 1)"
    if [ -n "$install_file" ] && [ ! -f "$dir/$install_file" ]; then
        echo "error: $rel references missing install script '$install_file'" >&2
        stale=1
        continue
    fi

    cur_pkgver="$(sed -n 's/^pkgver=//p' "$pkgbuild" | head -n 1)"
    target_pkgver="${NEW_PKGVER:-$cur_pkgver}"
    if [ -z "$expected_pkgver" ]; then
        expected_pkgver="$target_pkgver"
    elif [ "$target_pkgver" != "$expected_pkgver" ]; then
        echo "error: $rel has pkgver=$target_pkgver, expected $expected_pkgver across all Arch PKGBUILDs" >&2
        stale=1
    fi

    # Extract entries inside source=( ... )
    sources=()
    in_source=0
    while IFS= read -r line; do
        if [ "$in_source" -eq 0 ]; then
            if [[ "$line" =~ ^source=\( ]]; then
                in_source=1
                if [[ "$line" == *")"* ]]; then
                    inner="${line#source=(}"
                    inner="${inner%)*}"
                    for tok in $inner; do
                        tok="${tok#\'}" ; tok="${tok%\'}"
                        tok="${tok#\"}" ; tok="${tok%\"}"
                        [ -n "$tok" ] && sources+=("$tok")
                    done
                    in_source=0
                fi
            fi
        else
            if [[ "$line" =~ ^[[:space:]]*\) ]]; then
                in_source=0
                break
            fi
            trimmed="$(printf '%s' "$line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
            [ -z "$trimmed" ] && continue
            [[ "$trimmed" == \#* ]] && continue
            trimmed="${trimmed#\'}" ; trimmed="${trimmed%\'}"
            trimmed="${trimmed#\"}" ; trimmed="${trimmed%\"}"
            sources+=("$trimmed")
        fi
    done < "$pkgbuild"

    if [ "${#sources[@]}" -eq 0 ]; then
        echo "error: $rel has no source=() entries" >&2
        stale=1
        continue
    fi

    # Extract existing sha256sums=() entries so remote tarball sums are preserved on local refreshes
    existing_sums=()
    in_sums=0
    while IFS= read -r line; do
        if [ "$in_sums" -eq 0 ]; then
            if [[ "$line" =~ ^sha256sums=\( ]]; then
                in_sums=1
                if [[ "$line" == *")"* ]]; then
                    inner="${line#sha256sums=(}"
                    inner="${inner%)*}"
                    for tok in $inner; do
                        tok="${tok#\'}" ; tok="${tok%\'}"
                        tok="${tok#\"}" ; tok="${tok%\"}"
                        [ -n "$tok" ] && existing_sums+=("$tok")
                    done
                    in_sums=0
                fi
            fi
        else
            if [[ "$line" =~ ^[[:space:]]*\) ]]; then
                in_sums=0
                break
            fi
            trimmed="$(printf '%s' "$line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
            [ -z "$trimmed" ] && continue
            [[ "$trimmed" == \#* ]] && continue
            trimmed="${trimmed#\'}" ; trimmed="${trimmed%\'}"
            trimmed="${trimmed#\"}" ; trimmed="${trimmed%\"}"
            existing_sums+=("$trimmed")
        fi
    done < "$pkgbuild"

    # Compute expected sha256sums=( ... ) block
    new_block="sha256sums=("
    idx=0
    for entry in "${sources[@]}"; do
        existing="${existing_sums[$idx]:-}"
        if is_vcs_source "$entry"; then
            sum="SKIP"
        elif is_remote_archive "$entry"; then
            if [ -n "$NEW_SRC_SHA256" ]; then
                sum="$NEW_SRC_SHA256"
            elif is_valid_sha256 "$existing"; then
                sum="$existing"
            elif [ "$existing" = "SKIP" ] && [ "$REQUIRE_SRC_SHA" -eq 0 ]; then
                sum="SKIP"
            else
                echo "error: $rel has invalid or SKIP remote source sha256sum '$existing' for '$entry'" >&2
                stale=1
                sum="${existing:-SKIP}"
            fi

            if [ -z "$expected_remote_sha" ]; then
                expected_remote_sha="$sum"
            elif [ "$sum" != "$expected_remote_sha" ]; then
                echo "error: $rel remote source sha256sum '$sum' disagrees with '$expected_remote_sha'" >&2
                stale=1
            fi
        else
            local_file="$dir/$entry"
            if [ ! -f "$local_file" ]; then
                echo "error: $rel lists missing local source '$entry'" >&2
                stale=1
                continue 2
            fi
            sum="$(sha256_file "$local_file")"
        fi
        new_block+=$'\n'"    '$sum'"
        idx=$((idx + 1))
    done
    new_block+=$'\n'")"

    # Build updated PKGBUILD content
    tmp_file="$(mktemp)"
    old_block=""
    in_sums=0
    replaced=0
    pkgver_changed=0
    if [ -n "$NEW_PKGVER" ] && [ "$NEW_PKGVER" != "$cur_pkgver" ]; then
        pkgver_changed=1
    fi

    while IFS= read -r line || [ -n "$line" ]; do
        if [ "$in_sums" -eq 0 ]; then
            if [ "$pkgver_changed" -eq 1 ] && [[ "$line" =~ ^pkgver= ]]; then
                printf 'pkgver=%s\n' "$NEW_PKGVER" >> "$tmp_file"
            elif [ "$pkgver_changed" -eq 1 ] && [[ "$line" =~ ^pkgrel= ]]; then
                printf 'pkgrel=1\n' >> "$tmp_file"
            elif [[ "$line" =~ ^sha256sums=\( ]]; then
                old_block="$line"
                printf '%s\n' "$new_block" >> "$tmp_file"
                replaced=1
                if [[ "$line" != *")"* ]]; then
                    in_sums=1
                fi
            else
                printf '%s\n' "$line" >> "$tmp_file"
            fi
        else
            old_block+=$'\n'"$line"
            if [[ "$line" =~ ^[[:space:]]*\) ]]; then
                in_sums=0
            fi
        fi
    done < "$pkgbuild"

    if [ "$replaced" -eq 0 ]; then
        rm -f "$tmp_file"
        echo "error: $rel has no sha256sums=() block" >&2
        stale=1
        continue
    fi

    if ! cmp -s "$pkgbuild" "$tmp_file"; then
        if [ "$MODE" = "check" ]; then
            echo "STALE sha256sums in $rel" >&2
            echo "  Expected:" >&2
            printf '%s\n' "$new_block" | sed 's/^/    /' >&2
            rm -f "$tmp_file"
            stale=1
        else
            mv "$tmp_file" "$pkgbuild"
            echo "Updated $rel"
            updated=$((updated + 1))
        fi
    else
        rm -f "$tmp_file"
    fi
done

if [ "$MODE" = "check" ]; then
    if [ "$stale" -ne 0 ]; then
        echo "" >&2
        echo "One or more Arch PKGBUILDs failed checksum or consistency validation." >&2
        echo "Run: ./scripts/update-pkgbuild-sums.sh" >&2
        exit 1
    fi
    echo "All $checked Arch PKGBUILD checksums are up to date (pkgver=$expected_pkgver)."
else
    echo "Checked $checked Arch PKGBUILD(s); updated $updated."
fi
