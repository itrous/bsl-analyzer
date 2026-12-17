#!/usr/bin/env bash
# UPDATE_EXPECT=1 on a CRLF checkout (core.autocrlf=true on Windows).
#
# expect-test locates the closing delimiter of `expect![[...]]` by searching for LF-only
# text and panics on a CRLF file ("Couldn't find closing delimiter for `expect!`"), so the
# usual "set UPDATE_EXPECT=1 and rerun" does nothing there. This wrapper converts the named
# source files to LF, runs the tests with UPDATE_EXPECT=1, and converts them back to CRLF,
# also when the run fails. Covers exactly the files you list: the ones holding the
# `expect!` snapshots the run will rewrite. LF files are left alone, so it is a no-op
# wrapper on Linux. It also pins CARGO_WORKSPACE_DIR to this checkout (see below).
#
# Usage: scripts/update-expect.sh <file>... -- <cargo test args>
#   scripts/update-expect.sh crates/bsl-analyzer/src/bin/main.rs -- -p bsl-analyzer --bins cli_surface_snapshot -j 8
set -euo pipefail

cd "$(CDPATH= cd "$(dirname "${BASH_SOURCE[0]}")/.." >/dev/null && pwd)"

files=()
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do files+=("$1"); shift; done
if [ "${#files[@]}" -eq 0 ] || [ "${1-}" != -- ] || [ "$#" -lt 2 ]; then
    echo "usage: $0 <file>... -- <cargo test args>" >&2
    exit 2
fi
shift

# Do not detect CR with grep or awk here: with -U, Git for Windows' grep matches CR on EVERY
# line of a pure-LF file, and its gawk strips CR so `/\r$/` matches nothing even in a CRLF file.
# tr and cmp see the bytes.
has_cr() { [ "$(tr -dc '\r' < "$1" | wc -c | tr -d ' ')" -gt 0 ]; }
is_crlf() { tr -d '\r' < "$1" | sed 's/$/\r/' | cmp -s - "$1"; } # CR LF on every line, no lone CR

converted=()
restore() {
    local f status=0
    local pending=(${converted[@]+"${converted[@]}"})
    converted=()
    if [ "${#pending[@]}" -gt 0 ]; then
        for f in "${pending[@]}"; do
            # A file re-saved as CRLF during the run must not get a second CR; a final line
            # without a newline is refused before conversion.
            if ! sed -i 's/\r*$/\r/' "$f"; then
                echo "error: failed to restore CRLF in $f" >&2
                status=1
            fi
        done
    fi
    return "$status"
}
trap restore EXIT

for f in "${files[@]}"; do
    [ -f "$f" ] || { echo "no such file: $f" >&2; exit 2; }
    if [ -L "$f" ]; then
        echo "refusing $f: symlink, pass the file it points to" >&2
        exit 2
    fi
    if has_cr "$f"; then
        if [ -n "$(tail -c1 "$f")" ]; then
            echo "refusing $f: no newline at end of file" >&2
            exit 2
        fi
        if ! is_crlf "$f"; then
            echo "refusing $f: mixed line endings, convert it by hand first" >&2
            exit 2
        fi
        sed -i 's/\r$//' "$f"
        converted+=("$f")
    fi
done

# expect-test resolves relative file!() paths under CARGO_WORKSPACE_DIR and otherwise picks the
# TOPMOST ancestor holding a Cargo.toml, so inside a worktree nested under another checkout
# (temp/wt-*) it would read and rewrite the OUTER checkout's copy of the file. Pin it to the
# workspace cargo will actually build: the --manifest-path passed to cargo, or this checkout.
manifest=""
previous=""
for arg in "$@"; do
    if [ "$previous" = "--manifest-path" ]; then
        manifest="$arg"
        break
    fi
    case "$arg" in
        --)
            break
            ;;
        --manifest-path)
            previous="--manifest-path"
            ;;
        --manifest-path=*)
            manifest="${arg#--manifest-path=}"
            break
            ;;
    esac
done
root=""
locate=(cargo locate-project --workspace --message-format plain)
if [ -n "$manifest" ]; then
    locate+=(--manifest-path "$manifest")
fi
if manifest_path=$("${locate[@]}" 2>/dev/null) && [ -n "$manifest_path" ]; then
    root=$(dirname "$(printf '%s\n' "$manifest_path" | tr '\\' '/')")
fi
if [ -z "$root" ]; then
    if root=$(pwd -W 2>/dev/null); then
        :
    elif command -v cygpath >/dev/null 2>&1 && root=$(cygpath -m "$(pwd)" 2>/dev/null); then
        :
    else
        root=$(pwd)
    fi
fi
export CARGO_WORKSPACE_DIR="$root"

status=0
UPDATE_EXPECT=1 cargo test "$@" || status=$?
restore || status=1
trap - EXIT

for f in "${files[@]}"; do
    if has_cr "$f" && ! is_crlf "$f"; then
        echo "error: $f ended with mixed line endings" >&2
        status=1
    fi
done
exit "$status"
