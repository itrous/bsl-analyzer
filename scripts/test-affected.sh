#!/usr/bin/env bash
# Run tests (and optionally clippy) only for workspace crates affected by changes since BASE_REF.
# Intended for fast re-verification after `git merge origin/develop` when a full workspace test
# run already passed on the pre-merge commit:
#
#   scripts/test-affected.sh <pre_merge_sha>
#   scripts/test-affected.sh origin/develop --clippy
#   scripts/test-affected.sh <base_ref> --dry-run
#   scripts/test-affected.sh --self-test
set -euo pipefail

BASE_REF="origin/develop"
BASE_SET=0
RUN_CLIPPY=0
DRY_RUN=0
FORCE_CARGO_TEST=0
SELF_TEST=0
EXTRA_ARGS=()

while [ "$#" -gt 0 ]; do
    case "$1" in
        --clippy) RUN_CLIPPY=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --cargo-test) FORCE_CARGO_TEST=1; shift ;;
        --self-test) SELF_TEST=1; shift ;;
        -h|--help)
            sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        --) shift; EXTRA_ARGS=("$@"); break ;;
        -*)
            echo "error: unknown flag: $1" >&2
            exit 2
            ;;
        *)
            if [ "$BASE_SET" -eq 0 ]; then
                BASE_REF="$1"
                BASE_SET=1
                shift
            else
                echo "error: unexpected positional argument: $1" >&2
                exit 2
            fi
            ;;
    esac
done

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

RESOLVER_PY='
import json, pathlib, subprocess, sys

mode = sys.argv[1]
repo_root = pathlib.Path(sys.argv[2]).resolve()

meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=repo_root,
        text=True,
    )
)

packages = meta["packages"]
pkg_dirs = []
for pkg in packages:
    pdir = pathlib.Path(pkg["manifest_path"]).resolve().parent
    rel = pdir.relative_to(repo_root).as_posix()
    pkg_dirs.append((rel, pkg["name"]))
# Longest prefix first so nested crates (e.g. crates/bsl-platform/tools/html-parser) win.
pkg_dirs.sort(key=lambda item: len(item[0]), reverse=True)

workspace_names = {pkg["name"] for pkg in packages}
rev_deps = {name: set() for name in workspace_names}
for pkg in packages:
    name = pkg["name"]
    for dep in pkg.get("dependencies", []):
        dep_name = dep["name"]
        if dep_name in workspace_names and dep_name != name:
            rev_deps[dep_name].add(name)

def resolve_affected(changed_files):
    direct = set()
    for raw in changed_files:
        path = raw.strip().lstrip("./")
        if not path:
            continue
        if (
            path in ("Cargo.toml", "Cargo.lock", "clippy.toml", "rustfmt.toml")
            or path.startswith(".cargo/")
            or path.startswith("rust-toolchain")
            or path.startswith("fixtures/")
        ):
            return ("workspace", [])
        matched = False
        for rel, name in pkg_dirs:
            if path == rel or path.startswith(rel + "/"):
                direct.add(name)
                matched = True
                break
        if matched:
            continue
        if path.startswith("docs/"):
            # CLI doc-parity tests in bsl-analyzer include markdown files from docs/.
            direct.add("bsl-analyzer")
            continue
        if (
            path.startswith(".github/")
            or path.startswith("scripts/")
            or path.startswith("skills/")
            or path.startswith("examples/")
            or path.startswith("reports/")
            or path.startswith("extension/")
            or path.endswith(".md")
            or path in (".editorconfig", ".gitattributes", ".gitignore", "LICENSE-MIT", "NOTICE")
        ):
            continue
        # Unknown root-level file: play it safe and test the full workspace.
        return ("workspace", [])

    if not direct:
        return ("none", [])

    affected = set(direct)
    stack = list(direct)
    while stack:
        cur = stack.pop()
        for parent in rev_deps.get(cur, ()):
            if parent not in affected:
                affected.add(parent)
                stack.append(parent)
    return ("crates", sorted(affected))

if mode == "self-test":
    kind, crates = resolve_affected(["crates/mcp-server/src/state/overlay_retry.rs"])
    assert kind == "crates" and "mcp-server" in crates and "bsl-analyzer" in crates, (kind, crates)
    assert "ide" not in crates and "hir-ty" not in crates, crates

    kind, crates = resolve_affected(["crates/bsl-platform/tools/html-parser/src/lib.rs"])
    assert kind == "crates" and "html-parser" in crates and "bsl-platform" in crates, (kind, crates)
    assert "lexer" not in crates and "parser" not in crates, crates

    kind, crates = resolve_affected(["Cargo.lock"])
    assert kind == "workspace", (kind, crates)

    kind, crates = resolve_affected(["README.md", "scripts/test-affected.sh"])
    assert kind == "none" and crates == [], (kind, crates)

    kind, crates = resolve_affected(["docs/CI_REPORTERS.md"])
    assert kind == "crates" and crates == ["bsl-analyzer"], (kind, crates)

    print("test-affected.sh self-test: ok")
    sys.exit(0)

changed = [line for line in sys.stdin.read().splitlines() if line.strip()]
kind, crates = resolve_affected(changed)
print(kind)
for c in crates:
    print(c)
'

if [ "$SELF_TEST" -eq 1 ]; then
    python3 -c "$RESOLVER_PY" self-test "$REPO_ROOT"
    exit 0
fi

CHANGED_FILES="$(
    {
        git diff --name-only "${BASE_REF}...HEAD"
        git diff --name-only HEAD
        git ls-files --others --exclude-standard
    } | sort -u
)"

mapfile -t RESULT < <(printf '%s\n' "$CHANGED_FILES" | python3 -c "$RESOLVER_PY" resolve "$REPO_ROOT")
MODE="${RESULT[0]:-workspace}"
CRATES=("${RESULT[@]:1}")

if [ "$MODE" = "none" ]; then
    echo "test-affected: no workspace Rust crates affected since ${BASE_REF}"
    exit 0
fi

PKG_ARGS=()
if [ "$MODE" = "workspace" ]; then
    echo "test-affected: workspace-wide change detected since ${BASE_REF}; running --workspace"
    PKG_ARGS=(--workspace)
else
    echo "test-affected: ${#CRATES[@]} affected crate(s) since ${BASE_REF}: ${CRATES[*]}"
    for c in "${CRATES[@]}"; do
        PKG_ARGS+=(-p "$c")
    done
fi

if [ "$FORCE_CARGO_TEST" -eq 0 ] && command -v cargo-nextest >/dev/null 2>&1; then
    TEST_CMD=(cargo nextest run "${PKG_ARGS[@]}" "${EXTRA_ARGS[@]}")
else
    TEST_CMD=(cargo test "${PKG_ARGS[@]}" "${EXTRA_ARGS[@]}")
fi

CLIPPY_CMD=(cargo clippy "${PKG_ARGS[@]}" --all-targets -- -D warnings)

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$RUN_CLIPPY" -eq 1 ]; then
        printf 'DRY-RUN:'
        printf ' %q' "${CLIPPY_CMD[@]}"
        echo
    fi
    printf 'DRY-RUN:'
    printf ' %q' "${TEST_CMD[@]}"
    echo
    exit 0
fi

if [ "$RUN_CLIPPY" -eq 1 ]; then
    "${CLIPPY_CMD[@]}"
fi
"${TEST_CMD[@]}"
