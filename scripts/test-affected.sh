#!/usr/bin/env bash
# Run tests (and optionally clippy) only for workspace crates affected by changes since BASE_REF.
# Intended for fast verification in local worktrees and after `git merge origin/develop`:
#
#   scripts/test-affected.sh <pre_merge_sha>
#   scripts/test-affected.sh origin/develop --clippy
#   scripts/test-affected.sh origin/develop --direct-only --clippy
#   scripts/test-affected.sh <base_ref> --dry-run
#   scripts/test-affected.sh --self-test
set -euo pipefail

BASE_REF="origin/develop"
BASE_SET=0
RUN_CLIPPY=0
DIRECT_ONLY=0
DRY_RUN=0
USE_NEXTEST=0
SELF_TEST=0
EXTRA_ARGS=()

while [ "$#" -gt 0 ]; do
    case "$1" in
        --clippy) RUN_CLIPPY=1; shift ;;
        --direct-only) DIRECT_ONLY=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --cargo-test) USE_NEXTEST=0; shift ;;
        --nextest) USE_NEXTEST=1; shift ;;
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

# Disable incremental compilation by default to avoid multi-GB target/debug/incremental/
# write amplification in ephemeral worktrees (respect explicit caller override).
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"

# Cap local concurrency so parallel worktree runs do not saturate CPU or spill into swap.
if [ -z "${CI:-}" ]; then
    export RUST_TEST_THREADS="${RUST_TEST_THREADS:-6}"
    export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-6}"
    export RAYON_NUM_THREADS="${RAYON_NUM_THREADS:-4}"
fi

RESOLVER_PY='
import json, pathlib, subprocess, sys

mode = sys.argv[1]
repo_root = pathlib.Path(sys.argv[2]).resolve()
direct_only = len(sys.argv) > 3 and sys.argv[3] == "1"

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

def resolve_affected(changed_files, direct_only=False):
    direct = set()
    for raw in changed_files:
        path = raw.strip()
        while path.startswith("./"):
            path = path[2:]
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
            or path.startswith(".config/")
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

    if direct_only:
        return ("crates", sorted(direct))

    affected = set(direct)
    stack = list(direct)
    while stack:
        cur = stack.pop()
        for parent in rev_deps.get(cur, ()):
            if parent not in affected:
                affected.add(parent)
                stack.append(parent)
    # Workspace structural gates live in bsl-conventions and scan every crate; run it
    # after rev_deps expansion so changing one crate does not pull in all rev-deps of
    # bsl-conventions, while still enforcing dictionary & file-budget gates on every diff.
    if any(
        (raw.strip().lstrip("./").startswith(("crates/", "xtask/")) and raw.strip().endswith(".rs"))
        for raw in changed_files
    ):
        affected.add("bsl-conventions")
    return ("crates", sorted(affected))

if mode == "self-test":
    kind, crates = resolve_affected(["crates/mcp-server/src/state/overlay_retry.rs"])
    assert kind == "crates" and "mcp-server" in crates and "bsl-analyzer" in crates, (kind, crates)
    assert "bsl-conventions" in crates, crates
    assert "ide" not in crates and "hir-ty" not in crates, crates

    kind, crates = resolve_affected(["crates/bsl-platform/data/platform_overlays.json"], direct_only=True)
    assert kind == "crates" and crates == ["bsl-platform"], (kind, crates)

    kind, crates = resolve_affected(["crates/bsl-platform/tools/html-parser/src/lib.rs"])
    assert kind == "crates" and "html-parser" in crates and "bsl-platform" in crates, (kind, crates)
    assert "lexer" not in crates and "parser" not in crates, crates

    kind, crates = resolve_affected(["Cargo.lock"])
    assert kind == "workspace", (kind, crates)

    kind, crates = resolve_affected(["README.md", "scripts/test-affected.sh", ".config/nextest.toml", ".github/workflows/ci.yml"])
    assert kind == "none" and crates == [], (kind, crates)

    kind, crates = resolve_affected(["docs/CI_REPORTERS.md"])
    assert kind == "crates" and crates == ["bsl-analyzer"], (kind, crates)

    print("test-affected.sh resolver self-test: ok")
    sys.exit(0)

changed = [line for line in sys.stdin.read().splitlines() if line.strip()]
kind, crates = resolve_affected(changed, direct_only=direct_only)
print(kind)
for c in crates:
    print(c)
'

RUNNER_PY='
import concurrent.futures, json, os, pathlib, subprocess, sys, threading

def resolve_jobs(env):
    raw = (env.get("TEST_AFFECTED_JOBS") or "").strip()
    if raw:
        val = int(raw)
        if val < 1:
            raise ValueError(f"TEST_AFFECTED_JOBS must be >= 1, got {raw!r}")
        return val
    if env.get("CI"):
        return 1
    cpus = os.cpu_count() or 4
    return min(4, max(1, cpus // 4))

def order_tests_lpt(tests):
    def key(item):
        pkg_name, target_name, _pkg_dir, exe = item
        try:
            size = os.path.getsize(exe)
        except OSError:
            size = 0
        return (-size, pkg_name, target_name)
    return sorted(tests, key=key)

def run_test_binaries(tests, bin_exes, extra, jobs):
    ordered = order_tests_lpt(tests)
    if jobs <= 1 or len(ordered) <= 1:
        for pkg_name, target_name, pkg_dir, exe in ordered:
            print(f"=== Running {pkg_name}::{target_name} ({exe}) ===", flush=True)
            env = os.environ.copy()
            env.update(bin_exes)
            if pkg_dir:
                env["CARGO_MANIFEST_DIR"] = pkg_dir
            env["CARGO_PKG_NAME"] = pkg_name
            run = subprocess.run([exe, *extra], cwd=pkg_dir or None, env=env)
            if run.returncode != 0:
                return run.returncode
        return 0

    print(
        f"test-affected: running {len(ordered)} test binaries with jobs={jobs}",
        flush=True,
    )
    failed = threading.Event()

    def run_one(item):
        pkg_name, target_name, pkg_dir, exe = item
        if failed.is_set():
            return None
        env = os.environ.copy()
        env.update(bin_exes)
        if pkg_dir:
            env["CARGO_MANIFEST_DIR"] = pkg_dir
        env["CARGO_PKG_NAME"] = pkg_name
        proc = subprocess.run(
            [exe, *extra],
            cwd=pkg_dir or None,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        return (pkg_name, target_name, exe, proc.returncode, proc.stdout or "")

    first_err = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        futures = [pool.submit(run_one, item) for item in ordered]
        for fut in concurrent.futures.as_completed(futures):
            try:
                res = fut.result()
            except concurrent.futures.CancelledError:
                continue
            if res is None:
                continue
            pkg_name, target_name, exe, rc, output = res
            print(f"=== Running {pkg_name}::{target_name} ({exe}) ===", flush=True)
            if output:
                sys.stdout.write(output)
                if not output.endswith("\n"):
                    sys.stdout.write("\n")
                sys.stdout.flush()
            if rc != 0 and first_err == 0:
                first_err = rc
                failed.set()
                for pending in futures:
                    pending.cancel()
    return first_err

if sys.argv[1] == "--self-test":
    assert resolve_jobs({"TEST_AFFECTED_JOBS": "3"}) == 3
    assert resolve_jobs({"CI": "1"}) == 1
    assert 1 <= resolve_jobs({}) <= 4
    py = sys.executable
    rc_ok = run_test_binaries(
        [("p1", "t1", "", py), ("p2", "t2", "", py)],
        {},
        ["-c", "print(\"ok\")"],
        jobs=2,
    )
    assert rc_ok == 0, rc_ok
    rc_fail = run_test_binaries(
        [("p1", "fail", "", py), ("p2", "ok", "", py)],
        {},
        ["-c", "import os, sys; sys.exit(7 if os.environ.get(\"CARGO_PKG_NAME\") == \"p1\" else 0)"],
        jobs=2,
    )
    assert rc_fail == 7, rc_fail
    print("test-affected.sh self-test: ok")
    sys.exit(0)

n_crates = int(sys.argv[1])
selected = set(sys.argv[2:2 + n_crates])
extra = sys.argv[2 + n_crates:]
if extra and extra[0] == "--":
    extra = extra[1:]

meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        text=True,
    )
)
manifest_to_pkg = {
    str(pathlib.Path(pkg["manifest_path"]).resolve()): pkg["name"]
    for pkg in meta["packages"]
}

proc = subprocess.Popen(
    ["cargo", "test", "--workspace", "--no-run", "--message-format=json-render-diagnostics"],
    stdout=subprocess.PIPE,
    text=True,
)

tests = []
bin_exes = {}
assert proc.stdout is not None
for line in proc.stdout:
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if msg.get("reason") != "compiler-artifact":
        continue
    exe = msg.get("executable")
    if not exe:
        continue
    target = msg.get("target") or {}
    profile = msg.get("profile") or {}
    manifest_path = msg.get("manifest_path") or ""
    resolved_manifest = str(pathlib.Path(manifest_path).resolve()) if manifest_path else ""
    pkg_dir = str(pathlib.Path(resolved_manifest).parent) if resolved_manifest else ""
    pkg_name = manifest_to_pkg.get(resolved_manifest, "")
    if not profile.get("test") and "bin" in (target.get("kind") or []):
        bin_name = target.get("name")
        if bin_name:
            bin_exes[f"CARGO_BIN_EXE_{bin_name}"] = exe
    if profile.get("test") and pkg_name in selected:
        tests.append((pkg_name, target.get("name", ""), pkg_dir, exe))

rc = proc.wait()
if rc != 0:
    sys.exit(rc)

if not tests:
    print(f"test-affected: no test binaries compiled for {sorted(selected)}", file=sys.stderr)
    sys.exit(1)

sys.exit(run_test_binaries(tests, bin_exes, extra, resolve_jobs(os.environ)))
'

if [ "$SELF_TEST" -eq 1 ]; then
    python3 -c "$RESOLVER_PY" self-test "$REPO_ROOT"
    python3 -c "$RUNNER_PY" --self-test
    exit 0
fi

CHANGED_FILES="$(
    {
        git diff --name-only "${BASE_REF}...HEAD"
        git diff --name-only HEAD
        git ls-files --others --exclude-standard
    } | sort -u
)"

mapfile -t RESULT < <(printf '%s\n' "$CHANGED_FILES" | python3 -c "$RESOLVER_PY" resolve "$REPO_ROOT" "$DIRECT_ONLY")
MODE="${RESULT[0]:-workspace}"
CRATES=("${RESULT[@]:1}")

if [ "$MODE" = "none" ]; then
    echo "test-affected: no workspace Rust crates affected since ${BASE_REF}"
    exit 0
fi

# Opt-in escape hatch to force `--workspace` compilation; disabled by default (including in
# pio workspace-seed worktrees) so subset runs only compile and link the affected packages
# instead of relinking all workspace integration test binaries.
WORKSPACE_BUILD="${TEST_AFFECTED_WORKSPACE_BUILD:-0}"

PKG_ARGS=()
if [ "$MODE" = "workspace" ]; then
    echo "test-affected: workspace-wide change detected since ${BASE_REF}; running --workspace"
    PKG_ARGS=(--workspace)
else
    SCOPE_LABEL="affected"
    if [ "$DIRECT_ONLY" -eq 1 ]; then
        SCOPE_LABEL="direct"
    fi
    echo "test-affected: ${#CRATES[@]} ${SCOPE_LABEL} crate(s) since ${BASE_REF}: ${CRATES[*]}"
    for c in "${CRATES[@]}"; do
        PKG_ARGS+=(-p "$c")
    done
fi

if [ "$WORKSPACE_BUILD" -eq 1 ]; then
    CLIPPY_CMD=(cargo clippy --workspace --all-targets -- -D warnings)
else
    CLIPPY_CMD=(cargo clippy "${PKG_ARGS[@]}" --all-targets -- -D warnings)
fi

NEXTEST_FILTER=""
if [ "$MODE" = "crates" ]; then
    for c in "${CRATES[@]}"; do
        if [ -n "$NEXTEST_FILTER" ]; then
            NEXTEST_FILTER="${NEXTEST_FILTER} | "
        fi
        NEXTEST_FILTER="${NEXTEST_FILTER}package(${c})"
    done
fi

# Default to `cargo test` rather than `cargo-nextest`: tests share `PlatformDataInner` via a
# per-process OnceCell, so spawning one process per test under nextest multiplies startup cost.
HAS_CARGO_EXTRA_FLAG=0
for arg in "${EXTRA_ARGS[@]}"; do
    case "$arg" in
        --lib|--bins|--bin|--tests|--test|--doc|--examples|--example|--all-targets|--all-features|--features|--no-default-features)
            HAS_CARGO_EXTRA_FLAG=1
            break
            ;;
    esac
done

if [ "$USE_NEXTEST" -eq 1 ] && command -v cargo-nextest >/dev/null 2>&1; then
    if [ "$WORKSPACE_BUILD" -eq 1 ] && [ "$MODE" = "crates" ]; then
        TEST_CMD=(cargo nextest run --workspace -E "$NEXTEST_FILTER" "${EXTRA_ARGS[@]}")
    else
        TEST_CMD=(cargo nextest run "${PKG_ARGS[@]}" "${EXTRA_ARGS[@]}")
    fi
    RUN_WORKSPACE_BINARIES=0
elif [ "$WORKSPACE_BUILD" -eq 1 ] && [ "$MODE" = "crates" ] && [ "$HAS_CARGO_EXTRA_FLAG" -eq 0 ]; then
    TEST_CMD=(cargo test --workspace --no-run --message-format=json-render-diagnostics)
    RUN_WORKSPACE_BINARIES=1
else
    TEST_CMD=(cargo test "${PKG_ARGS[@]}" "${EXTRA_ARGS[@]}")
    RUN_WORKSPACE_BINARIES=0
fi

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$RUN_CLIPPY" -eq 1 ]; then
        printf 'DRY-RUN:'
        printf ' %q' "${CLIPPY_CMD[@]}"
        echo
    fi
    printf 'DRY-RUN:'
    printf ' %q' "${TEST_CMD[@]}"
    echo
    if [ "$RUN_WORKSPACE_BINARIES" -eq 1 ]; then
        printf 'DRY-RUN: run compiled test binaries for: %s\n' "${CRATES[*]}"
    fi
    exit 0
fi

if [ "$RUN_CLIPPY" -eq 1 ]; then
    "${CLIPPY_CMD[@]}"
fi

if [ "$RUN_WORKSPACE_BINARIES" -eq 1 ]; then
    python3 -c "$RUNNER_PY" "${#CRATES[@]}" "${CRATES[@]}" "${EXTRA_ARGS[@]}"
else
    "${TEST_CMD[@]}"
fi
