#!/usr/bin/env bash
# UPDATE_EXPECT=1 on a CRLF checkout (core.autocrlf=true on Windows).
#
# expect-test 1.5.1 treats CR as part of the line when locating `expect!` delimiters and
# its format_patch inserts LF, so updating a snapshot in a CRLF file leaves mixed line
# endings and a whole-file diff instead of just the snapshot. This wrapper converts the
# named source files to LF, runs the tests with UPDATE_EXPECT=1, and converts them back
# to CRLF, also when the run fails. Covers exactly the files you list: the ones holding
# the `expect!` snapshots the run will rewrite. LF files are left alone, so it is a no-op
# wrapper on Linux. It also pins CARGO_WORKSPACE_DIR to the workspace cargo builds (see below).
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

CR=$(printf '\r')

# Do not detect CR with grep or awk here: with -U, Git for Windows' grep matches CR on EVERY
# line of a pure-LF file, and its gawk strips CR so `/\r$/` matches nothing even in a CRLF file.
# tr and cmp see the bytes. sed is used without -i and with a literal CR so BSD sed works too.
has_cr() { [ "$(tr -dc "$CR" < "$1" | wc -c | tr -d ' ')" -gt 0 ]; }
is_crlf() {
    [ -z "$(tail -c1 "$1")" ] || return 1
    tr -d "$CR" < "$1" | sed "s/\$/$CR/" | cmp -s - "$1"
}

sed_in_place() {
    local file="$1" tmp status=0
    shift
    tmp="${file}.update-expect.$$.tmp"
    if sed "$@" "$file" > "$tmp"; then
        if ! cat "$tmp" > "$file"; then status=1; fi
    else
        status=1
    fi
    rm -f "$tmp"
    return "$status"
}

restore_file() {
    local file="$1"
    if [ -z "$(tail -c1 "$file")" ]; then
        sed_in_place "$file" "s/$CR*\$/$CR/"
    else
        # Leave an unterminated final line without a trailing CR.
        sed_in_place "$file" -e "\$!s/$CR*\$/$CR/" -e "\$s/$CR*\$//"
    fi
}

converted=()
restore() {
    local f status=0
    local pending=(${converted[@]+"${converted[@]}"})
    converted=()
    if [ "${#pending[@]}" -gt 0 ]; then
        for f in "${pending[@]}"; do
            if ! restore_file "$f"; then
                echo "error: failed to restore CRLF in $f" >&2
                status=1
            fi
        done
    fi
    return "$status"
}

# A sibling process may have temporarily converted the file to LF already. Its pid marker
# keeps this run from mistaking LF for the original format and lets it restore CRLF too.
marked=()
mark_file() {
    local dir="$1.update-expect-crlf.d"
    mkdir -p "$dir"
    : > "$dir/$$"
    marked+=("$1")
}
unmark_markers() {
    local f
    for f in ${marked[@]+"${marked[@]}"}; do
        rm -f "$f.update-expect-crlf.d/$$"
        rmdir "$f.update-expect-crlf.d" 2>/dev/null || true
    done
    marked=()
}
cleanup() {
    local status=$?
    trap - EXIT
    restore || status=1
    unmark_markers
    exit "$status"
}
trap cleanup EXIT

for f in "${files[@]}"; do
    [ -f "$f" ] || { echo "no such file: $f" >&2; exit 2; }
    if [ -L "$f" ]; then
        echo "refusing $f: symlink, pass the file it points to" >&2
        exit 2
    fi
    marker_dir="${f}.update-expect-crlf.d"
    marker_active=0
    if [ -d "$marker_dir" ]; then
        for pidfile in "$marker_dir"/*; do
            [ -e "$pidfile" ] || continue
            pid="${pidfile##*/}"
            if kill -0 "$pid" 2>/dev/null; then
                marker_active=1
            else
                rm -f "$pidfile"
            fi
        done
        rmdir "$marker_dir" 2>/dev/null || true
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
        mark_file "$f"
        sed_in_place "$f" "s/$CR\$//"
        converted+=("$f")
    elif [ "$marker_active" = 1 ]; then
        mark_file "$f"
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
    manifest_path="${manifest_path%"$CR"}"
    case "$(uname -s)" in
        MINGW*|MSYS*|CYGWIN*)
            manifest_path=$(printf '%s\n' "$manifest_path" | tr '\\' '/')
            ;;
    esac
    root=$(dirname "$manifest_path")
fi
if [ -n "$manifest" ] && [ -z "$root" ]; then
    echo "error: cannot locate workspace for --manifest-path $manifest" >&2
    exit 2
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
unmark_markers
trap - EXIT

for f in "${files[@]}"; do
    if has_cr "$f" && ! is_crlf "$f"; then
        echo "error: $f ended with mixed line endings" >&2
        status=1
    fi
done
exit "$status"
