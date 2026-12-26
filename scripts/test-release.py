#!/usr/bin/env python3
"""Check the Release workflow's nightly selection and publication decisions.

The real Bash blocks from `.github/workflows/release.yml` run against a fake `gh`
and real `jq`; the workflow wiring is checked structurally, and the real
`get_latest_tag` from `scripts/build-macos.sh` is exercised on a local origin.
"""

from pathlib import Path
import json
import os
import re
import subprocess
import tempfile


root = Path(__file__).resolve().parents[1]
workflow = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
macos_script = (root / "scripts/build-macos.sh").read_text(encoding="utf-8")

DECISION_STEP = "Decide nightly build"
PUBLISH_STEP = "Publish nightly prerelease"

marker = re.search(r"\njobs:\n", workflow)
assert marker, "workflow has no jobs section"
header = workflow[:marker.start()]
jobs_text = workflow[marker.end():]

job_starts = list(re.finditer(r"^  ([A-Za-z0-9_-]+):\n", jobs_text, re.MULTILINE))
assert job_starts, "no jobs found"
jobs = {}
for index, match in enumerate(job_starts):
    end = job_starts[index + 1].start() if index + 1 < len(job_starts) else len(jobs_text)
    jobs[match.group(1)] = jobs_text[match.start():end]

assert set(jobs) == {"prepare", "build", "verify-linux-compat", "scan", "release"}, list(jobs)
# The scan lives in a reusable workflow, so its job has no steps of its own.
scan = jobs.pop("scan")
assert workflow.count("strategy:") == 1, "expected one build matrix"
assert "always()" not in workflow, "publication must not use always()"


def steps_of(job):
    steps_match = re.search(r"^    steps:\n", job, re.MULTILINE)
    assert steps_match, "job has no steps"
    body = job[steps_match.end():]
    starts = list(re.finditer(r"^      - ", body, re.MULTILINE))
    assert starts, "no steps found"
    steps = []
    for index, start in enumerate(starts):
        end = starts[index + 1].start() if index + 1 < len(starts) else len(body)
        steps.append(body[start.start():end])
    return steps


def step_name(step):
    match = re.search(r"^(?:      - |        )name:\s*(.*)$", step, re.MULTILINE)
    return match.group(1).strip() if match else None


def named_step(job, name):
    matches = [step for step in steps_of(job) if step_name(step) == name]
    assert len(matches) == 1, f"expected one step {name!r}, got {len(matches)}"
    return matches[0]


def step_index(job, name):
    names = [step_name(step) for step in steps_of(job)]
    assert name in names, f"step {name!r} not in {names}"
    return names.index(name)


def run_script(step):
    lines = step.splitlines()
    for index, line in enumerate(lines):
        if re.match(r"^        run: \|\s*$", line):
            block = []
            for content in lines[index + 1:]:
                if content == "":
                    block.append("")
                    continue
                if content.startswith(" " * 10):
                    block.append(content[10:])
                    continue
                break
            return "\n".join(block) + "\n"
    raise AssertionError(f"no literal run block in step:\n{step}")


def step_if(step):
    match = re.search(r"^(?:      - |        )if:\s*(.*)$", step, re.MULTILINE)
    return match.group(1).strip() if match else None


def normalized(text):
    return " ".join(text.split())


# Workflow triggers and concurrency.
on_block = re.search(r"^on:\n(.*?)(?=^[A-Za-z])", header, re.MULTILINE | re.DOTALL)
assert on_block, "no on: block"
assert re.search(r"^  push:\n    tags: \[\"v\*\"\]$", on_block.group(1), re.MULTILINE), \
    "Release must stay triggered by push tags v*"
assert "branches:" not in on_block.group(1), "push must not trigger on branches"
assert re.search(
    r"^  schedule:\n    - cron: ['\"]0 4 \* \* \*['\"]$",
    on_block.group(1), re.MULTILINE,
), "nightly schedule must be 0 4 * * *"
concurrency = re.search(r"^concurrency:\n(.*?)(?=^[A-Za-z])", header, re.MULTILINE | re.DOTALL)
assert concurrency, "workflow has no concurrency group"
group_line = re.search(r"^  group: (.*)$", concurrency.group(1), re.MULTILINE)
assert group_line, "concurrency has no group"
group = group_line.group(1)
assert normalized(group) == (
    "${{ github.event_name == 'schedule' && "
    "format('release-nightly-{0}', github.sha) || "
    "format('release-push-{0}', github.run_id) }}"
), group
assert re.search(r"^  cancel-in-progress: false$", concurrency.group(1), re.MULTILINE)

# prepare job.
prepare = jobs["prepare"]
assert re.search(r"^    runs-on: ubuntu-latest$", prepare, re.MULTILINE)
assert re.search(r"^    permissions:\n      contents: read$", prepare, re.MULTILINE), \
    "prepare needs contents: read"
outputs = re.search(
    r"^    outputs:\n      build: \$\{\{ steps\.([A-Za-z0-9_-]+)\.outputs\.build \}\}$",
    prepare, re.MULTILINE,
)
assert outputs, "prepare must expose build output"
decision = named_step(prepare, DECISION_STEP)
assert step_if(decision) is None, f"{DECISION_STEP} must run unconditionally: {step_if(decision)}"
assert re.search(r"^        id: " + re.escape(outputs.group(1)) + r"$", decision, re.MULTILINE)
assert re.search(r"^        shell: bash$", decision, re.MULTILINE)
assert "env:\n          GH_TOKEN: ${{ github.token }}" in decision, \
    f"{DECISION_STEP} must receive GH_TOKEN from github.token"
decision_script = run_script(decision)
assert decision_script.startswith("set -euo pipefail\n")
assert "GITHUB_OUTPUT" in decision_script
assert "GITHUB_REF" in decision_script
assert decision_script.count("gh api --paginate --slurp") == 2
assert "tags?per_page=100" in decision_script and "releases?per_page=100" in decision_script
assert "jq " in decision_script or "jq -" in decision_script

# build job.
build = jobs["build"]
assert re.search(r"^    needs: prepare$", build, re.MULTILINE)
build_if = re.search(r"^    if: (.*)$", build, re.MULTILINE)
assert build_if, "build has no if condition"
assert normalized(build_if.group(1)) == "${{ success() && needs.prepare.outputs.build == 'true' }}", \
    build_if.group(1)
assert re.search(r"^    runs-on: \$\{\{ matrix\.os \}\}$", build, re.MULTILINE), \
    "build must run on matrix.os"
assert re.search(r"^    container: \$\{\{ matrix\.container \}\}$", build, re.MULTILINE), \
    "build must bind container to matrix.container"

matrix_include = re.search(
    r"^    strategy:\n      matrix:\n        include:\n(.*?)(?=^    steps:\n)",
    build, re.MULTILINE | re.DOTALL,
)
assert matrix_include, "build has no strategy.matrix.include block"
matrix_entries = []
current_entry = None
for raw_line in matrix_include.group(1).splitlines():
    stripped = raw_line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    item_match = re.match(r"^          - ([A-Za-z0-9_-]+):\s*(.*)$", raw_line)
    if item_match:
        current_entry = {}
        matrix_entries.append(current_entry)
        key, value = item_match.group(1), item_match.group(2).strip()
    else:
        field_match = re.match(r"^            ([A-Za-z0-9_-]+):\s*(.*)$", raw_line)
        assert field_match and current_entry is not None, f"unexpected matrix line: {raw_line!r}"
        key, value = field_match.group(1), field_match.group(2).strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
        value = value[1:-1]
    current_entry[key] = value

assert len(matrix_entries) == 3, matrix_entries
matrix_by_platform = {}
for entry in matrix_entries:
    platform = entry.get("platform")
    assert platform and platform not in matrix_by_platform, f"bad matrix platform: {entry}"
    matrix_by_platform[platform] = entry

expected_matrix = {
    "linux-amd64": {
        "os": "ubuntu-latest",
        "container": "ubuntu:22.04",
        "target": "x86_64-unknown-linux-gnu",
        "ext": "",
    },
    "windows-amd64": {
        "os": "windows-latest",
        "container": "",
        "target": "x86_64-pc-windows-msvc",
        "ext": ".exe",
        "rustflags": "-C target-feature=+crt-static",
    },
    "darwin-arm64": {
        "os": "macos-latest",
        "container": "",
        "target": "aarch64-apple-darwin",
        "ext": "",
    },
}
assert set(matrix_by_platform) == set(expected_matrix), matrix_by_platform
for platform, expected_fields in expected_matrix.items():
    actual_entry = matrix_by_platform[platform]
    for field, expected_value in expected_fields.items():
        actual_value = actual_entry.get(field, "")
        assert actual_value == expected_value, (
            f"matrix entry {platform!r} mismatch on {field!r}: {actual_value!r} != {expected_value!r}"
        )

container_platforms = [
    platform for platform, entry in matrix_by_platform.items() if entry.get("container", "") != ""
]
assert container_platforms == ["linux-amd64"], container_platforms

checkout_steps = [step for step in steps_of(build) if "uses: actions/checkout@v7" in step]
assert len(checkout_steps) == 1, "build must have one checkout step"
checkout = checkout_steps[0]
assert "ref: ${{ github.event_name == 'schedule' && github.sha || '' }}" in checkout, \
    "schedule must check out the event SHA, push keeps the default ref"
verify_step = named_step(build, "Verify scheduled checkout")
assert normalized(step_if(verify_step) or "") == "${{ github.event_name == 'schedule' }}"
verify_script = run_script(verify_step)
assert 'git -c safe.directory="$PWD" rev-parse HEAD' in verify_script
assert "$GITHUB_SHA" in verify_script and "exit 1" in verify_script
build_steps = steps_of(build)
checkout_index = build_steps.index(checkout)
verify_index = build_steps.index(verify_step)
cargo_indices = [i for i, step in enumerate(build_steps) if "cargo build --locked --release" in step]
assert cargo_indices, "no release build step"
assert checkout_index < verify_index < cargo_indices[0], \
    "checkout must be verified against GITHUB_SHA before compiling"
assert re.search(
    r"cargo build --locked --release --target \$\{\{ matrix\.target \}\} "
    r"--bin bsl-analyzer --bin bsl-analyzer-app",
    build,
)
glibc = named_step(build, "Verify glibc floor")
glibc_script = run_script(glibc)
assert "${{ matrix.target }}" in glibc_script, "glibc gate must use matrix.target"
assert "GLIBC_2.34" in glibc_script
assert 'if [ -z "$max" ]' in glibc_script

# verify-linux-compat and release jobs.
verify = jobs["verify-linux-compat"]
verify_steps = steps_of(verify)
assert re.search(r"^    needs: build$", verify, re.MULTILINE)
smoke = named_step(verify, "Run on Debian 12")
smoke_script = run_script(smoke)
assert smoke_script.count("--network none") == 3
assert "bsl-analyzer-app-linux-amd64 --version" in smoke_script
assert "bsl-analyzer-linux-amd64 --launcher-version" in smoke_script
assert "bsl-native-check-linux-amd64 --help" in smoke_script
assert "defaults:" not in workflow, "workflow defaults must not override the shell fail-fast"
assert not re.search(r"^        shell:", smoke, re.MULTILINE), \
    "Run on Debian 12 must keep the Actions default shell with errexit"

# The scan compares the built Linux binary with the previous release. A stable tag stops on
# any answer that used to work; a nightly stops only when the server crashes.
assert re.search(r"^    needs: build$", scan, re.MULTILINE)
assert re.search(r"^    uses: \./\.github/workflows/release-scan\.yml$", scan, re.MULTILINE)
assert "artifact: binaries-linux-amd64" in scan
assert "strict: ${{ github.event_name == 'push' }}" in scan
assert not re.search(r"^    if:", scan, re.MULTILINE), "the scan must run for every build"
scan_workflow = (root / ".github/workflows/release-scan.yml").read_text(encoding="utf-8")
assert "continue-on-error" not in scan_workflow, "no gate may ignore failures"
assert re.search(r"^permissions:\n  contents: read$", scan_workflow, re.MULTILINE)

release = jobs["release"]
assert re.search(r"^    needs: \[build, verify-linux-compat, scan\]$", release, re.MULTILINE)
for permission in ("contents: write", "id-token: write", "attestations: write"):
    assert permission in release

release_steps = steps_of(release)
release_names = [step_name(step) for step in release_steps]
checksums = named_step(release, "Generate checksums")
checksums_script = run_script(checksums)
assert "sha256sum -- bsl-* > checksums.txt" in checksums_script
assert not re.search(r"^        shell:", checksums, re.MULTILINE), \
    "Generate checksums must use the Actions default shell with errexit"
attest = named_step(release, "Attest build provenance")
attest_uses = re.findall(r"^        uses: (\S+)$", attest, re.MULTILINE)
assert attest_uses == ["actions/attest-build-provenance@v4"], attest_uses
subject_path = re.search(
    r"^          subject-path: \|\n((?:            .*\n?)+)", attest, re.MULTILINE
)
assert subject_path, "attestation subject-path block not found"
subject_patterns = [line.strip() for line in subject_path.group(1).splitlines() if line.strip()]
assert subject_patterns == [
    "artifacts/bsl-analyzer-*",
    "artifacts/bsl-native-check-*",
], subject_patterns
assert not any(pattern.startswith(("!", "#")) for pattern in subject_patterns), subject_patterns
publish = named_step(release, PUBLISH_STEP)
publish_script = run_script(publish)
assert "env:\n          GH_TOKEN: ${{ github.token }}" in publish
assert "gh release create" in publish_script

stable_steps = [step for step in release_steps if "softprops/action-gh-release@v3" in step]
assert len(stable_steps) == 1, "expected the stable release publisher"
stable = stable_steps[0]
stable_if = step_if(stable)
assert normalized(stable_if or "") == "${{ github.event_name == 'push' }}", stable_if
publish_if = step_if(publish)
assert normalized(publish_if or "") == "${{ success() && github.event_name == 'schedule' }}", publish_if
assert stable_if != publish_if
assert "files: artifacts/*" in stable and "generate_release_notes: true" in stable
stable_with = re.search(r"^        with:\n((?:          .*\n?)+)", stable, re.MULTILINE)
assert stable_with, "stable publisher has no with block"
stable_keys = re.findall(r"^          ([A-Za-z0-9_-]+):", stable_with.group(1), re.MULTILINE)
assert stable_keys == ["files", "generate_release_notes"], stable_keys

assert release_names.index("Generate checksums") < release_names.index("List artifacts")
assert release_names.index("List artifacts") < release_names.index("Attest build provenance")
attest_index = release_steps.index(attest)
assert attest_index < release_steps.index(stable) < release_steps.index(publish)
assert workflow.count("gh release create") == 1
assert not re.search(r"gh release (?:delete|upload)", workflow)
assert "git tag" not in workflow and "git push" not in workflow
assert workflow.count("GH_TOKEN:") == 2, "GH_TOKEN only on the query and publication steps"

# Mandatory gates must not be disabled, ignored or event-filtered.
assert "continue-on-error" not in workflow, "no gate may ignore failures"
job_conditions = {
    name: re.search(r"^    if: (.*)$", job, re.MULTILINE)
    for name, job in jobs.items()
}
assert job_conditions["build"], "build must check prepare output"
for name in ("prepare", "verify-linux-compat", "release"):
    assert job_conditions[name] is None, f"unexpected job condition on {name}"
allowed_event_ifs = {("build", "Verify scheduled checkout"), ("release", PUBLISH_STEP)}
for job_name, job in jobs.items():
    for step in steps_of(job):
        condition = step_if(step) or ""
        if "github.event_name" not in condition:
            continue
        allowed = (job_name, step_name(step)) in allowed_event_ifs or (
            job_name == "release" and "softprops/action-gh-release@v3" in step
        )
        assert allowed, f"unexpected event condition on {job_name}/{step_name(step)}: {condition}"
assert step_if(smoke) is None, "smoke gate must run unconditionally"
assert step_if(checksums) is None, "checksums gate must run unconditionally"
assert step_if(attest) is None, "attestation gate must run unconditionally"
glibc_if = normalized(step_if(glibc) or "")
assert glibc_if in {"matrix.container != ''", "${{ matrix.container != '' }}"}, glibc_if
assert "github.event_name" not in glibc_if
assert step_if(named_step(build, "Build")) is None
uploads = [step for step in build_steps if "uses: actions/upload-artifact@v7" in step]
assert len(uploads) == 1, "build must upload its matrix artifacts"
assert "name: binaries-${{ matrix.platform }}" in uploads[0]
assert "path: artifacts/" in uploads[0]
smoke_downloads = [
    step for step in verify_steps if "uses: actions/download-artifact@v8" in step
]
assert len(smoke_downloads) == 1, "smoke must download the Linux artifacts"
assert "name: binaries-linux-amd64" in smoke_downloads[0]
assert "path: artifacts" in smoke_downloads[0]
release_downloads = [
    step for step in release_steps if "uses: actions/download-artifact@v8" in step
]
assert len(release_downloads) == 1, "release must download all matrix artifacts"
release_download = release_downloads[0]
assert "path: artifacts" in release_download and "merge-multiple: true" in release_download
assert "name:" not in release_download
assert "pattern: binaries-*" in release_download, "the scan map must not become a release file"
assert verify_steps.index(smoke_downloads[0]) < verify_steps.index(smoke)
assert release_steps.index(release_download) < release_steps.index(checksums)
for step in uploads + smoke_downloads + release_downloads:
    assert step_if(step) is None, f"artifact transfer must be unconditional: {step}"
for name, expected in (
    ("Build native check executor", "runner.os != 'macOS'"),
    ("Package (unix)", "runner.os != 'Windows'"),
    ("Package (windows)", "runner.os == 'Windows'"),
):
    condition = normalized(step_if(named_step(build, name)) or "")
    assert condition in {expected, f"${{{{ {expected} }}}}"}, (name, condition)


def package_copies(name):
    script = run_script(named_step(build, name))
    return [
        normalized(line)
        for line in script.splitlines()
        if line.strip().startswith("cp ")
    ]


unix_copies = package_copies("Package (unix)")
assert unix_copies == [
    "cp target/${{ matrix.target }}/release/bsl-analyzer artifacts/bsl-analyzer-${{ matrix.platform }}",
    "cp target/${{ matrix.target }}/release/bsl-analyzer-app artifacts/bsl-analyzer-app-${{ matrix.platform }}",
    "cp target/${{ matrix.target }}/release/bsl-native-check artifacts/bsl-native-check-${{ matrix.platform }}",
], unix_copies
windows_copies = package_copies("Package (windows)")
assert windows_copies == [
    "cp target/${{ matrix.target }}/release/bsl-analyzer.exe artifacts/bsl-analyzer-${{ matrix.platform }}.exe",
    "cp target/${{ matrix.target }}/release/bsl-analyzer-app.exe artifacts/bsl-analyzer-app-${{ matrix.platform }}.exe",
    "cp target/${{ matrix.target }}/release/bsl-native-check.exe artifacts/bsl-native-check-${{ matrix.platform }}.exe",
], windows_copies

build_order = {
    name: build_steps.index(named_step(build, name))
    for name in (
        "Build",
        "Build native check executor",
        "Verify glibc floor",
        "Package (unix)",
        "Package (windows)",
    )
}
upload_index = build_steps.index(uploads[0])
assert build_order["Build"] < build_order["Verify glibc floor"]
assert build_order["Build native check executor"] < build_order["Verify glibc floor"]
for package_name in ("Package (unix)", "Package (windows)"):
    assert build_order["Build"] < build_order[package_name]
    assert build_order["Build native check executor"] < build_order[package_name]
    assert build_order["Verify glibc floor"] < build_order[package_name] < upload_index, package_name

# Run the real decision and publication scripts against a fake gh.
FAKE_GH = """#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
with open(os.environ["FAKE_GH_LOG"], "a", encoding="utf-8") as log:
    log.write(json.dumps(args, ensure_ascii=False) + "\\n")

if args[:1] == ["api"]:
    if os.environ.get("FAKE_GH_API_FAIL"):
        sys.stderr.write("simulated API failure\\n")
        sys.exit(1)
    if len(args) < 2:
        sys.exit(2)
    path = args[-1]
    fail_path = os.environ.get("FAKE_GH_API_FAIL_PATH")
    if fail_path and path.endswith(fail_path):
        sys.stderr.write("simulated API failure on " + path + "\\n")
        sys.exit(1)
    if path.endswith("/tags?per_page=100"):
        key = "FAKE_GH_TAGS_FILE"
    elif path.endswith("/releases?per_page=100"):
        key = "FAKE_GH_RELEASES_FILE"
    else:
        sys.stderr.write("unexpected API path: " + path + "\\n")
        sys.exit(2)
    with open(os.environ[key], "rb") as source:
        sys.stdout.buffer.write(source.read())
    sys.exit(0)
if args[:2] == ["release", "create"]:
    if os.environ.get("FAKE_GH_CREATE_FAIL"):
        sys.stderr.write("simulated create failure\\n")
        sys.exit(1)
    tag = args[2]
    target = args[args.index("--target") + 1]
    tag_sha = os.environ.get("FAKE_GH_CREATE_TAG_SHA") or target
    is_draft = "--draft" in args
    tags_file = os.environ["FAKE_GH_TAGS_FILE"]
    releases_file = os.environ["FAKE_GH_RELEASES_FILE"]
    # GitHub only creates a Git tag when a release is published; a draft release
    # keeps tag_name as a pending tag and does not add an entry to /tags.
    if not is_draft:
        with open(tags_file, encoding="utf-8") as source:
            pages = json.load(source)
        if not pages:
            pages = [[]]
        if not any(item.get("name") == tag for page in pages for item in page):
            pages[0].append({"name": tag, "commit": {"sha": tag_sha}})
        with open(tags_file, "w", encoding="utf-8") as sink:
            json.dump(pages, sink)
    with open(releases_file, encoding="utf-8") as source:
        releases = json.load(source)
    if not releases:
        releases = [[]]
    releases[0].append({
        "tag_name": tag,
        "draft": is_draft,
        "prerelease": "--prerelease" in args,
        "target_commitish": target,
    })
    if os.environ.get("FAKE_GH_EXTRA_DRAFT_RELEASE"):
        releases[0].append({
            "tag_name": tag,
            "draft": True,
            "prerelease": True,
            "target_commitish": target,
        })
    with open(releases_file, "w", encoding="utf-8") as sink:
        json.dump(releases, sink)
    sys.exit(0)
if args[:2] == ["release", "edit"]:
    tag = args[2]
    if "--draft=false" in args:
        releases_file = os.environ["FAKE_GH_RELEASES_FILE"]
        tags_file = os.environ["FAKE_GH_TAGS_FILE"]
        with open(releases_file, encoding="utf-8") as source:
            releases = json.load(source)
        target = None
        for page in releases:
            for item in page:
                if item.get("tag_name") == tag:
                    item["draft"] = False
                    target = item.get("target_commitish")
        with open(releases_file, "w", encoding="utf-8") as sink:
            json.dump(releases, sink)
        tag_sha = os.environ.get("FAKE_GH_CREATE_TAG_SHA") or target
        if tag_sha:
            with open(tags_file, encoding="utf-8") as source:
                pages = json.load(source)
            if not pages:
                pages = [[]]
            if not any(item.get("name") == tag for page in pages for item in page):
                pages[0].append({"name": tag, "commit": {"sha": tag_sha}})
            with open(tags_file, "w", encoding="utf-8") as sink:
                json.dump(pages, sink)
    sys.exit(0)
sys.stderr.write("unexpected gh invocation: " + repr(args) + "\\n")
sys.exit(2)
"""

SHA = "1111111111111111111111111111111111111111"
OTHER = "2222222222222222222222222222222222222222"
TAG = f"nightly-{SHA}"
REPO = "itrous/bsl-analyzer"


def fake_gh_env(directory, log):
    binary = directory / "bin"
    binary.mkdir()
    gh = binary / "gh"
    gh.write_text(FAKE_GH, encoding="utf-8")
    gh.chmod(0o755)
    return binary, {"FAKE_GH_LOG": str(log)}


def write_json(path, value):
    path.write_text(value if isinstance(value, str) else json.dumps(value), encoding="utf-8")


def run_decision(*, event, ref, tags, releases, api_fail=False, api_fail_path=None, sha=SHA):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        log = directory / "gh.log"
        log.write_text("", encoding="utf-8")
        binary, extra = fake_gh_env(directory, log)
        tags_file = directory / "tags.json"
        releases_file = directory / "releases.json"
        write_json(tags_file, tags)
        write_json(releases_file, releases)
        output = directory / "github_output"
        output.write_text("", encoding="utf-8")
        env = os.environ.copy()
        env.update(extra)
        env.update({
            "PATH": f"{binary}:{env['PATH']}",
            "GITHUB_EVENT_NAME": event,
            "GITHUB_REF": ref,
            "GITHUB_SHA": sha,
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_OUTPUT": str(output),
            "GH_TOKEN": "fake-token",
            "FAKE_GH_TAGS_FILE": str(tags_file),
            "FAKE_GH_RELEASES_FILE": str(releases_file),
        })
        if api_fail:
            env["FAKE_GH_API_FAIL"] = "1"
        if api_fail_path:
            env["FAKE_GH_API_FAIL_PATH"] = api_fail_path
        proc = subprocess.run(
            ["bash", "-c", decision_script], cwd=directory, env=env,
            capture_output=True, text=True, check=False,
        )
        lines = output.read_text(encoding="utf-8").splitlines()
        calls = [json.loads(line) for line in (directory / "gh.log").read_text().splitlines() if line]
        return proc, lines, calls


def tag(name, sha=SHA):
    return {"name": name, "commit": {"sha": sha}}


def release(tag_name, *, draft=False, prerelease=False):
    return {"tag_name": tag_name, "draft": draft, "prerelease": prerelease}


def expect_decision(case, *, tags, releases, build, ref="refs/heads/develop",
                    event="schedule", api_fail=False):
    proc, lines, calls = run_decision(
        event=event, ref=ref, tags=tags, releases=releases, api_fail=api_fail,
    )
    assert proc.returncode == 0, f"{case}: {proc.returncode}\n{proc.stdout}\n{proc.stderr}"
    assert lines == [f"build={build}"], f"{case}: {lines}"
    if event == "push" or ref != "refs/heads/develop":
        assert calls == [], f"{case}: unexpected gh calls {calls}"
    else:
        assert calls == [
            ["api", "--paginate", "--slurp", f"repos/{REPO}/tags?per_page=100"],
            ["api", "--paginate", "--slurp", f"repos/{REPO}/releases?per_page=100"],
        ], f"{case}: {calls}"
    return proc


def expect_error(case, *, tags, releases, api_fail=False, api_fail_path=None, mentions=None):
    proc, lines, calls = run_decision(
        event="schedule", ref="refs/heads/develop", tags=tags, releases=releases,
        api_fail=api_fail, api_fail_path=api_fail_path,
    )
    assert proc.returncode != 0, f"{case}: expected failure, got {proc.returncode}"
    assert "build=true" not in "\n".join(lines), f"{case}: granted a build: {lines}"
    assert not any(line.startswith("build=") for line in lines), f"{case}: outputs {lines}"
    if mentions is not None:
        assert mentions in proc.stdout + proc.stderr, f"{case}: missing {mentions!r}"
    assert 1 <= len(calls) <= 2 and all(call[:1] == ["api"] for call in calls), f"{case}: {calls}"


# I1: schedule on develop with a new SHA builds; another ref does not; push never asks the API.
expect_decision(
    "new develop snapshot",
    tags=[[tag("v0.4.8", OTHER)]],
    releases=[[release("v0.4.8")]],
    build="true",
)
expect_decision(
    "schedule on another branch",
    tags=[[tag("v0.4.8", OTHER)]],
    releases=[[release("v0.4.8")]],
    build="false",
    ref="refs/heads/main",
)
expect_decision(
    "push tag ignores failing API",
    tags="not json",
    releases="not json",
    build="true",
    event="push",
    ref="refs/tags/v1.2.3",
    api_fail=True,
)
expect_decision(
    "empty pages",
    tags=[[]],
    releases=[[]],
    build="true",
)
expect_decision(
    "no pages",
    tags=[],
    releases=[],
    build="true",
)

# I2: already published snapshots and public stables skip the matrix.
expect_decision(
    "published nightly on second page",
    tags=[[tag("v0.4.8", OTHER)], [tag(TAG)]],
    releases=[[release("v0.4.8")], [release(TAG, prerelease=True)]],
    build="false",
)
expect_decision(
    "published nightly on first page",
    tags=[[tag(TAG)]],
    releases=[[release(TAG, prerelease=True)]],
    build="false",
)
for stable_name in ("v1.2", "v1.2.3", "vnext"):
    expect_decision(
        f"stable {stable_name} on S",
        tags=[[tag(stable_name)]],
        releases=[[release(stable_name)]],
        build="false",
    )
expect_decision(
    "stable tag on another SHA",
    tags=[[tag("v1.2", OTHER)]],
    releases=[[release("v1.2")]],
    build="true",
)
expect_decision(
    "stable tag with draft release",
    tags=[[tag("v1.2.3")]],
    releases=[[release("v1.2.3", draft=True)]],
    build="true",
)
expect_decision(
    "stable tag without release",
    tags=[[tag("v1.2.3")]],
    releases=[[]],
    build="true",
)
expect_decision(
    "stable tag with prerelease only",
    tags=[[tag("v1.2.3")]],
    releases=[[release("v1.2.3", prerelease=True)]],
    build="true",
)
expect_decision(
    "stable tag with slash is outside v* filter",
    tags=[[tag("v1/2")]],
    releases=[[release("v1/2")]],
    build="true",
)
expect_decision(
    "stable v1.2 on second page",
    tags=[[tag("v0.4.8", OTHER)], [tag("v1.2")]],
    releases=[[release("v0.4.8")], [release("v1.2")]],
    build="false",
)
expect_decision(
    "one unpublished and one published stable tag on S",
    tags=[[tag("v1.2.3"), tag("v1.2.4")]],
    releases=[[release("v1.2.4")]],
    build="false",
)
expect_decision(
    "non-v tag with published release does not count as stable",
    tags=[[tag("release-1.0")]],
    releases=[[release("release-1.0")]],
    build="true",
)
expect_decision(
    "similar nightly tag is not exact",
    tags=[[tag(f"{TAG}-extra", OTHER)]],
    releases=[[release(f"{TAG}-extra", prerelease=True)]],
    build="true",
)

# Read/parse errors and occupied names fail visibly without a build decision.
expect_error("API failure on tags", tags=[[tag("other", OTHER)]], releases=[[]], api_fail=True)
expect_error(
    "API failure on releases",
    tags=[[tag("other", OTHER)]],
    releases=[[]],
    api_fail_path="/releases?per_page=100",
)
expect_error("invalid JSON in tags", tags="not json", releases="[]")
expect_error("invalid JSON in releases", tags="[[]]", releases="not json")
expect_error("empty API output", tags="", releases="[[]]")
expect_error("API error object", tags='{"message":"Bad credentials"}', releases="[]")
expect_error("tag without release", tags=[[tag(TAG)]], releases=[[]], mentions=TAG)
expect_error("draft release without tag", tags=[[]], releases=[[release(TAG, draft=True)]], mentions=TAG)
expect_error("draft release with tag on S", tags=[[tag(TAG)]], releases=[[release(TAG, draft=True)]], mentions=TAG)
expect_error("duplicate nightly tag on S", tags=[[tag(TAG), tag(TAG)]], releases=[[release(TAG, prerelease=True)]], mentions=TAG)
expect_error("published nightly without tag", tags=[[]], releases=[[release(TAG, prerelease=True)]], mentions=TAG)
expect_error("nightly tag on another SHA", tags=[[tag(TAG, OTHER)]], releases=[[]], mentions=TAG)
expect_error(
    "wrong published SHA",
    tags=[[tag(TAG, OTHER)]],
    releases=[[release(TAG, prerelease=True)]],
    mentions=TAG,
)
expect_error(
    "nightly tag on S with wrong release kind",
    tags=[[tag(TAG)]],
    releases=[[release(TAG)]],
    mentions=TAG,
)
expect_error(
    "nightly name with conflicting second release",
    tags=[[tag(TAG)]],
    releases=[[release(TAG, prerelease=True), release(TAG, draft=True)]],
    mentions=TAG,
)
expect_error("tag without commit", tags=[[{"name": "v1.2.3"}]], releases=[[]])
expect_error(
    "tag with non-string SHA",
    tags=[[{"name": "v1.2.3", "commit": {"sha": 123}}]],
    releases=[[]],
)
expect_error(
    "release without prerelease",
    tags=[[tag("v1.2.3")]],
    releases=[[{"tag_name": "v1.2.3", "draft": False}]],
)
expect_error(
    "release with non-boolean draft",
    tags=[[tag("v1.2.3")]],
    releases=[[{"tag_name": "v1.2.3", "draft": 0, "prerelease": False}]],
)
expect_error(
    "tag with empty SHA",
    tags=[[tag("v1.2.3", "")]],
    releases=[[release("v1.2.3")]],
)
expect_error("tag with short SHA", tags=[[tag("v1.2.3", "abc123")]], releases=[[]])
expect_error("tag with non-hex SHA", tags=[[tag("v1.2.3", "g" * 40)]], releases=[[]])
expect_error(
    "tag with trailing LF SHA",
    tags=[[tag("v1.2.3", SHA + "\n")]],
    releases=[[release("v1.2.3")]],
)
expect_error("tag with empty name", tags=[[{"name": "", "commit": {"sha": SHA}}]], releases=[[]])
expect_error(
    "release with empty tag_name",
    tags=[[]],
    releases=[[{"tag_name": "", "draft": False, "prerelease": False}]],
)

EXPECTED_ARTIFACTS = [
    "bsl-analyzer-linux-amd64",
    "bsl-analyzer-windows-amd64.exe",
    "bsl-analyzer-darwin-arm64",
    "bsl-analyzer-app-linux-amd64",
    "bsl-analyzer-app-windows-amd64.exe",
    "bsl-analyzer-app-darwin-arm64",
    "bsl-native-check-linux-amd64",
    "bsl-native-check-windows-amd64.exe",
    "checksums.txt",
]


# Publication script: full artifact set, free name, create argv/notes and visible failures.
def run_publish(
    *,
    create_fail=False,
    files=None,
    tags=None,
    releases=None,
    create_tag_sha=None,
    extra_draft_release=False,
):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        log = directory / "gh.log"
        log.write_text("", encoding="utf-8")
        binary, extra = fake_gh_env(directory, log)
        tags_file = directory / "tags.json"
        releases_file = directory / "releases.json"
        write_json(tags_file, [[]] if tags is None else tags)
        write_json(releases_file, [[]] if releases is None else releases)
        artifacts = directory / "artifacts"
        artifacts.mkdir()
        for name in (EXPECTED_ARTIFACTS if files is None else files):
            (artifacts / name).write_bytes(b"fixture")
        env = os.environ.copy()
        env.update(extra)
        env.update({
            "PATH": f"{binary}:{env['PATH']}",
            "GITHUB_SHA": SHA,
            "GITHUB_REPOSITORY": REPO,
            "GH_TOKEN": "fake-token",
            "FAKE_GH_TAGS_FILE": str(tags_file),
            "FAKE_GH_RELEASES_FILE": str(releases_file),
        })
        if create_fail:
            env["FAKE_GH_CREATE_FAIL"] = "1"
        if create_tag_sha is not None:
            env["FAKE_GH_CREATE_TAG_SHA"] = create_tag_sha
        if extra_draft_release:
            env["FAKE_GH_EXTRA_DRAFT_RELEASE"] = "1"
        proc = subprocess.run(
            ["bash", "-c", publish_script], cwd=directory, env=env,
            capture_output=True, text=True, check=False,
        )
        calls = [json.loads(line) for line in (directory / "gh.log").read_text().splitlines() if line]
        final_tags = json.loads(tags_file.read_text(encoding="utf-8"))
        final_releases = json.loads(releases_file.read_text(encoding="utf-8"))
        return proc, calls, final_tags, final_releases


publish_failures = []

proc, calls, final_tags, final_releases = run_publish()
publish_queries = [
    ["api", "--paginate", "--slurp", f"repos/{REPO}/tags?per_page=100"],
    ["api", "--paginate", "--slurp", f"repos/{REPO}/releases?per_page=100"],
]
assert calls[:2] == publish_queries, calls
create_calls = [call for call in calls if call[:2] == ["release", "create"]]
assert len(create_calls) == 1, calls
argv = create_calls[0]
assert argv[:3] == ["release", "create", TAG], argv
artifacts_on_cli = [item for item in argv if item.startswith("artifacts/")]
assert sorted(artifacts_on_cli) == [f"artifacts/{name}" for name in sorted(EXPECTED_ARTIFACTS)], argv
for expected_pair in (
    ("--repo", REPO),
    ("--target", SHA),
    ("--title", f"Nightly {SHA}"),
):
    index = argv.index(expected_pair[0])
    assert argv[index + 1] == expected_pair[1], argv
assert "--prerelease" in argv and "--latest=false" in argv
notes = argv[argv.index("--notes") + 1]
for needle in (
    TAG,
    f"/commit/{SHA}",
    "не stable",
    "перф-гейт не гарантирован",
    "Версия CLI — базовая",
    "bsl-analyzer-app",
    f"/{SHA}/README.md#nightly",
):
    assert needle in notes, f"notes missing {needle!r}: {notes}"

if proc.returncode != 0:
    publish_failures.append(
        "clean nightly publish failed under realistic GitHub draft-tag behavior "
        f"(rc={proc.returncode}, stderr={proc.stderr.strip()!r}, "
        f"final_tags={final_tags}, final_releases={final_releases})"
    )

edit_calls = [call for call in calls if call[:2] == ["release", "edit"]]
if "--draft" in argv or "gh release edit" in workflow or edit_calls:
    publish_failures.append(
        "nightly publish uses --draft + gh release edit instead of single-step "
        "gh release create with --latest=false and built-in draft cleanup "
        f"(create_argv={argv}, workflow_edit_count={workflow.count('gh release edit')})"
    )

if proc.returncode == 0:
    assert len(calls) == 5 and calls[3:] == publish_queries, calls
    assert final_tags == [[tag(TAG, SHA)]], final_tags
    assert final_releases == [[{
        "tag_name": TAG,
        "draft": False,
        "prerelease": True,
        "target_commitish": SHA,
    }]], final_releases
    dup_proc_e2e, _, _, _ = run_publish(extra_draft_release=True)
    if dup_proc_e2e.returncode == 0:
        publish_failures.append(
            "end-to-end publish accepted duplicate release records for the same nightly tag "
            "(published prerelease + concurrent draft)"
        )

# Post-publish state check must reject duplicate release records for the same tag.
state_jq_match = re.search(r"cat > \"\$tmp/state\.jq\" <<'JQ'\n(.*?)\nJQ", publish_script, re.DOTALL)
if state_jq_match:
    with tempfile.TemporaryDirectory() as temp:
        t = Path(temp)
        (t / "state.jq").write_text(state_jq_match.group(1) + "\n", encoding="utf-8")
        write_json(t / "tags.json", [[tag(TAG, SHA)]])
        write_json(t / "releases.json", [[release(TAG, prerelease=True), release(TAG, draft=True, prerelease=True)]])
        dup_proc = subprocess.run(
            [
                "jq", "-nr",
                "--arg", "mode", "published",
                "--arg", "S", SHA,
                "--arg", "T", TAG,
                "--slurpfile", "tags", str(t / "tags.json"),
                "--slurpfile", "releases", str(t / "releases.json"),
                "-f", str(t / "state.jq"),
            ],
            capture_output=True, text=True, check=False,
        )
        if dup_proc.returncode == 0 and dup_proc.stdout.strip() == "ok":
            publish_failures.append(
                "published state check accepted duplicate release records for the same nightly tag "
                "(published prerelease + concurrent draft)"
            )

for case, kwargs in (
    ("partial artifact set", {"files": EXPECTED_ARTIFACTS[3:6] + ["checksums.txt"]}),
    ("extra artifact in directory", {"files": EXPECTED_ARTIFACTS + ["extra.bin"]}),
    ("tag appeared before publish", {"tags": [[tag(TAG, OTHER)]]}),
    ("release appeared before publish", {"tags": [[tag(TAG)]], "releases": [[release(TAG, prerelease=True)]]}),
    ("malformed release before publish", {"tags": [[tag("v1.2.3")]], "releases": [[{"tag_name": "v1.2.3", "draft": False}]]}),
):
    proc, calls, _, _ = run_publish(**kwargs)
    assert proc.returncode != 0, f"{case}: expected failure"
    assert not any(call[:2] == ["release", "create"] for call in calls), f"{case}: {calls}"

proc, calls, _, _ = run_publish(create_fail=True)
assert proc.returncode != 0, "create failure must fail the step"
assert len(calls) == 3 and calls[2][:2] == ["release", "create"], calls
assert sum(call[:2] == ["release", "create"] for call in calls) == 1, calls
assert not any(call[:2] == ["release", "edit"] or call[:2] == ["release", "delete"] for call in calls), calls

proc, calls, _, _ = run_publish(create_tag_sha=OTHER)
assert proc.returncode != 0, "wrong tag SHA after publication must fail the step"
assert sum(call[:2] == ["release", "create"] for call in calls) == 1, calls
assert not any(call[:2] == ["release", "edit"] for call in calls), calls

# The real macOS tag discovery skips nightly-* tags.
function = re.search(
    r"^get_latest_tag\(\) \{\n.*?^\}$", macos_script, re.MULTILINE | re.DOTALL
)
assert function, "get_latest_tag not found in scripts/build-macos.sh"
function_text = function.group(0)
assert "--exclude='nightly-*'" in function_text
with tempfile.TemporaryDirectory() as temp:
    base = Path(temp)
    origin = base / "origin.git"
    work = base / "work"
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    empty_config = base / "gitconfig"
    empty_config.write_text("", encoding="utf-8")
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = str(empty_config)
    subprocess.run(["git", "init", "--bare", str(origin)], check=True, capture_output=True, env=env)
    subprocess.run(["git", "init", str(work)], check=True, capture_output=True, env=env)
    git_config = ["git", "-C", str(work), "config"]
    subprocess.run(git_config + ["user.email", "test@example.com"], check=True, env=env)
    subprocess.run(git_config + ["user.name", "Test"], check=True, env=env)
    subprocess.run(git_config + ["commit.gpgsign", "false"], check=True, env=env)
    subprocess.run(git_config + ["tag.gpgSign", "false"], check=True, env=env)
    (work / "file").write_text("one\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(work), "add", "file"], check=True, env=env)
    subprocess.run(["git", "-C", str(work), "commit", "-m", "one"], check=True, capture_output=True, env=env)
    subprocess.run(
        ["git", "-C", str(work), "tag", "-a", "v1.2.3", "-m", "stable"],
        check=True, capture_output=True, env=env,
    )
    subprocess.run(["git", "-C", str(work), "remote", "add", "origin", str(origin)], check=True, env=env)
    subprocess.run(["git", "-C", str(work), "push", "origin", "HEAD", "--tags"], check=True, capture_output=True, env=env)
    (work / "file").write_text("two\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(work), "commit", "-am", "two"], check=True, capture_output=True, env=env)
    nightly_tag = "nightly-" + subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    subprocess.run(["git", "-C", str(work), "tag", nightly_tag], check=True, env=env)
    subprocess.run(["git", "-C", str(work), "push", "origin", "HEAD", "--tags"], check=True, capture_output=True, env=env)
    without_exclude = subprocess.run(
        ["git", "-C", str(work), "describe", "--tags", "--abbrev=0"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    assert without_exclude == nightly_tag, without_exclude
    result = subprocess.run(
        ["bash", "-c", f"set -euo pipefail\n{function_text}\nget_latest_tag"],
        cwd=work, check=True, capture_output=True, text=True, env=env,
    )
    assert result.stdout.strip() == "v1.2.3", result.stdout

    # Verify scheduled checkout accepts matching HEAD and rejects a moved branch.
    head_sha = subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    first_sha = subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD~1"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    verify_ok = subprocess.run(
        ["bash", "-c", verify_script],
        cwd=work, env={**env, "GITHUB_SHA": head_sha},
        capture_output=True, text=True, check=False,
    )
    assert verify_ok.returncode == 0, verify_ok
    verify_bad = subprocess.run(
        ["bash", "-c", verify_script],
        cwd=work, env={**env, "GITHUB_SHA": first_sha},
        capture_output=True, text=True, check=False,
    )
    assert verify_bad.returncode != 0 and "::error::" in verify_bad.stdout, verify_bad

    # Fresh clone fetching tags from origin still skips nightly-* tags.
    clone = base / "clone"
    subprocess.run(["git", "clone", str(origin), str(clone)], check=True, capture_output=True, env=env)
    subprocess.run(["git", "-C", str(clone), "tag", "-d", nightly_tag], check=True, capture_output=True, env=env)
    clone_result = subprocess.run(
        ["bash", "-c", f"set -euo pipefail\n{function_text}\nget_latest_tag"],
        cwd=clone, check=True, capture_output=True, text=True, env=env,
    )
    assert clone_result.stdout.strip() == "v1.2.3", clone_result.stdout

    # Same commit with both stable and nightly tags still selects the stable tag.
    subprocess.run(["git", "-C", str(work), "checkout", "--quiet", first_sha], check=True, env=env)
    subprocess.run(["git", "-C", str(work), "tag", f"nightly-{first_sha}"], check=True, env=env)
    same_commit_result = subprocess.run(
        ["bash", "-c", f"set -euo pipefail\n{function_text}\nget_latest_tag"],
        cwd=work, check=True, capture_output=True, text=True, env=env,
    )
    assert same_commit_result.stdout.strip() == "v1.2.3", same_commit_result.stdout

    # Repository with only nightly-* tags returns empty output rather than a nightly tag.
    nightly_only_origin = base / "nightly-only-origin.git"
    nightly_only = base / "nightly-only"
    subprocess.run(["git", "init", "--bare", str(nightly_only_origin)], check=True, capture_output=True, env=env)
    subprocess.run(["git", "init", str(nightly_only)], check=True, capture_output=True, env=env)
    for k, v in (
        ("user.email", "test@example.com"),
        ("user.name", "Test"),
        ("commit.gpgsign", "false"),
        ("tag.gpgSign", "false"),
    ):
        subprocess.run(["git", "-C", str(nightly_only), "config", k, v], check=True, env=env)
    (nightly_only / "file").write_text("only\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(nightly_only), "add", "file"], check=True, env=env)
    subprocess.run(["git", "-C", str(nightly_only), "commit", "-m", "only"], check=True, capture_output=True, env=env)
    only_sha = subprocess.run(
        ["git", "-C", str(nightly_only), "rev-parse", "HEAD"],
        check=True, capture_output=True, text=True, env=env,
    ).stdout.strip()
    subprocess.run(["git", "-C", str(nightly_only), "tag", f"nightly-{only_sha}"], check=True, env=env)
    subprocess.run(
        ["git", "-C", str(nightly_only), "remote", "add", "origin", str(nightly_only_origin)],
        check=True, env=env,
    )
    subprocess.run(
        ["git", "-C", str(nightly_only), "push", "origin", "HEAD", "--tags"],
        check=True, capture_output=True, env=env,
    )
    empty_result = subprocess.run(
        ["bash", "-c", f"set -euo pipefail\n{function_text}\nget_latest_tag"],
        cwd=nightly_only, check=True, capture_output=True, text=True, env=env,
    )
    assert empty_result.stdout.strip() == "", empty_result.stdout

# Execute the real glibc floor gate bound to the Linux matrix entry and per-binary objdump argv.
LINUX_GLIBC_BINS = ("bsl-analyzer", "bsl-analyzer-app", "bsl-native-check")
linux_target = matrix_by_platform[container_platforms[0]]["target"]
glibc_exec_script = glibc_script.replace("${{ matrix.target }}", linux_target)
expected_bin_paths = [f"target/{linux_target}/release/{name}" for name in LINUX_GLIBC_BINS]

FAKE_OBJDUMP = """#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
if len(args) != 2 or args[0] != "-T":
    sys.stderr.write("unexpected objdump argv: " + repr(args) + "\\n")
    sys.exit(2)
bin_path = args[1]
if not os.path.isfile(bin_path):
    sys.stderr.write("missing binary: " + bin_path + "\\n")
    sys.exit(2)
with open(os.environ["FAKE_OBJDUMP_LOG"], "a", encoding="utf-8") as log:
    log.write(bin_path + "\\n")
outputs = json.loads(os.environ["FAKE_OBJDUMP_MAP"])
if bin_path not in outputs:
    sys.stderr.write("unexpected binary path: " + bin_path + "\\n")
    sys.exit(2)
sys.stdout.write(outputs[bin_path])
"""

ok_glibc = "00000000 GLIBC_2.34 foo\n00000000 GLIBC_2.17 bar\n"
bad_glibc = "00000000 GLIBC_2.35 foo\n00000000 GLIBC_2.34 bar\n"

glibc_cases = [
    ("all three linux binaries at GLIBC_2.34", {p: ok_glibc for p in expected_bin_paths}, True),
]
for target_bin in expected_bin_paths:
    glibc_cases.append((
        f"{target_bin} at GLIBC_2.35 rejected",
        {p: (bad_glibc if p == target_bin else ok_glibc) for p in expected_bin_paths},
        False,
    ))
    glibc_cases.append((
        f"{target_bin} with empty objdump output rejected",
        {p: ("" if p == target_bin else ok_glibc) for p in expected_bin_paths},
        False,
    ))

for case, out_map, expect_ok in glibc_cases:
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        rel_dir = directory / f"target/{linux_target}/release"
        rel_dir.mkdir(parents=True)
        for bin_name in LINUX_GLIBC_BINS:
            (rel_dir / bin_name).write_bytes(b"elf")
        fake_bin = directory / "bin"
        fake_bin.mkdir()
        objdump_log = directory / "objdump.log"
        objdump_log.write_text("", encoding="utf-8")
        objdump = fake_bin / "objdump"
        objdump.write_text(FAKE_OBJDUMP, encoding="utf-8")
        objdump.chmod(0o755)
        env = os.environ.copy()
        env["PATH"] = f"{fake_bin}:{env['PATH']}"
        env["FAKE_OBJDUMP_LOG"] = str(objdump_log)
        env["FAKE_OBJDUMP_MAP"] = json.dumps(out_map)
        proc = subprocess.run(
            ["bash", "-c", glibc_exec_script],
            cwd=directory, env=env, capture_output=True, text=True, check=False,
        )
        assert (proc.returncode == 0) == expect_ok, f"{case}: rc={proc.returncode}\n{proc.stdout}\n{proc.stderr}"
        if expect_ok:
            checked_paths = [
                line for line in objdump_log.read_text(encoding="utf-8").splitlines() if line
            ]
            assert checked_paths == expected_bin_paths, (
                f"{case}: expected objdump on all 3 distinct binaries {expected_bin_paths}, got {checked_paths}"
            )

# Execute the real Debian 12 smoke script under bash -e (Actions default) with fake docker.
for fail_on in (0, 1, 2, 3):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        artifacts = directory / "artifacts"
        artifacts.mkdir()
        for bin_name in (
            "bsl-analyzer-app-linux-amd64",
            "bsl-analyzer-linux-amd64",
            "bsl-native-check-linux-amd64",
        ):
            (artifacts / bin_name).write_bytes(b"elf")
        fake_bin = directory / "bin"
        fake_bin.mkdir()
        docker_log = directory / "docker.log"
        docker_log.write_text("", encoding="utf-8")
        docker = fake_bin / "docker"
        docker.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "log_path = os.environ['FAKE_DOCKER_LOG']\n"
            "lines = [l for l in open(log_path, encoding='utf-8').read().splitlines() if l]\n"
            "call_num = len(lines) + 1\n"
            "with open(log_path, 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if call_num == int(os.environ['FAKE_DOCKER_FAIL_ON']):\n"
            "    sys.exit(1)\n",
            encoding="utf-8",
        )
        docker.chmod(0o755)
        env = os.environ.copy()
        env["PATH"] = f"{fake_bin}:{env['PATH']}"
        env["FAKE_DOCKER_LOG"] = str(docker_log)
        env["FAKE_DOCKER_FAIL_ON"] = str(fail_on)
        proc = subprocess.run(
            ["bash", "-e", "-c", smoke_script],
            cwd=directory, env=env, capture_output=True, text=True, check=False,
        )
        recorded = [json.loads(line) for line in docker_log.read_text(encoding="utf-8").splitlines() if line]
        expected_invocations = [
            [
                "run", "--rm", "--network", "none", "-v",
                f"{directory}/artifacts:/a:ro", "debian:12",
                "/a/bsl-analyzer-app-linux-amd64", "--version",
            ],
            [
                "run", "--rm", "--network", "none", "-v",
                f"{directory}/artifacts:/a:ro", "debian:12",
                "/a/bsl-analyzer-linux-amd64", "--launcher-version",
            ],
            [
                "run", "--rm", "--network", "none", "-v",
                f"{directory}/artifacts:/a:ro", "debian:12",
                "/a/bsl-native-check-linux-amd64", "--help",
            ],
        ]
        if fail_on == 0:
            assert proc.returncode == 0, proc
            assert recorded == expected_invocations, recorded
        else:
            assert proc.returncode != 0, f"expected smoke failure on call {fail_on}"
            assert recorded == expected_invocations[:fail_on], (
                f"expected smoke stop at call {fail_on}, got {recorded}"
            )

# Execute the real checksum generation script and verify integrity checks.
EXPECTED_BINARIES = [name for name in EXPECTED_ARTIFACTS if name != "checksums.txt"]
with tempfile.TemporaryDirectory() as temp:
    directory = Path(temp)
    artifacts = directory / "artifacts"
    artifacts.mkdir()
    for index, name in enumerate(EXPECTED_BINARIES):
        (artifacts / name).write_bytes(f"binary-{index}-{name}".encode("utf-8"))
    gen_proc = subprocess.run(
        ["bash", "-e", "-c", checksums_script],
        cwd=directory, capture_output=True, text=True, check=False,
    )
    assert gen_proc.returncode == 0, gen_proc
    checksum_lines = (artifacts / "checksums.txt").read_text(encoding="utf-8").splitlines()
    listed = [line.split()[1] for line in checksum_lines]
    assert sorted(listed) == sorted(EXPECTED_BINARIES) and len(listed) == len(EXPECTED_BINARIES), listed
    verify_cs = subprocess.run(
        ["sha256sum", "-c", "checksums.txt"],
        cwd=artifacts, capture_output=True, text=True, check=False,
    )
    assert verify_cs.returncode == 0, verify_cs
    (artifacts / "bsl-native-check-linux-amd64").write_bytes(b"tampered")
    tampered_cs = subprocess.run(
        ["sha256sum", "-c", "checksums.txt"],
        cwd=artifacts, capture_output=True, text=True, check=False,
    )
    assert tampered_cs.returncode != 0, "tampered binary must fail sha256sum -c"
    fake_bin = directory / "bin"
    fake_bin.mkdir()
    failing_sha = fake_bin / "sha256sum"
    failing_sha.write_text("#!/usr/bin/env python3\nimport sys\nsys.exit(1)\n", encoding="utf-8")
    failing_sha.chmod(0o755)
    fail_env = os.environ.copy()
    fail_env["PATH"] = f"{fake_bin}:{fail_env['PATH']}"
    fail_proc = subprocess.run(
        ["bash", "-e", "-c", checksums_script],
        cwd=directory, env=fail_env, capture_output=True, text=True, check=False,
    )
    assert fail_proc.returncode != 0, "Generate checksums must not ignore sha256sum failure"

# Verify README Nightly section placement, instructions, executable Linux snippet and launcher contract.
readme = (root / "README.md").read_text(encoding="utf-8")
nightly_headings = re.findall(r"^#+\s+Nightly\s*$", readme, re.MULTILINE | re.IGNORECASE)
assert len(nightly_headings) == 1, f"expected one Nightly heading for #nightly anchor, got {nightly_headings}"
nightly_match = re.search(r"^### Nightly\n(.*?)(?=^## |\Z)", readme, re.MULTILINE | re.DOTALL)
assert nightly_match, "### Nightly section not found in README.md"
nightly_section = nightly_match.group(1)
install_blocks = list(re.finditer(
    r"<!-- INSTALL_URL(?:_WINDOWS)?:github -->.*?<!-- /INSTALL_URL(?:_WINDOWS)? -->",
    readme, re.DOTALL,
))
assert len(install_blocks) == 2, f"expected two INSTALL_URL blocks, found {len(install_blocks)}"
assert nightly_match.start() > install_blocks[-1].end(), "Nightly section must follow INSTALL_URL blocks"
for block in install_blocks:
    assert "### Nightly" not in block.group(0), "Nightly section must sit outside INSTALL_URL blocks"
for required_text in (
    "https://github.com/itrous/bsl-analyzer/releases",
    "nightly-",
    "bsl-analyzer-app-linux-amd64",
    "bsl-analyzer-app-darwin-arm64",
    "bsl-analyzer-app-windows-amd64.exe",
    "shasum -a 256 -c -",
    "Get-FileHash -Algorithm SHA256",
    "latest",
    "self-update",
    "--launcher-use",
    "BSL_ANALYZER_VERSION",
):
    assert required_text in nightly_section, f"README Nightly section missing {required_text!r}"

snippet_match = re.search(r"```bash\n(.*?)\n```", nightly_section, re.DOTALL)
assert snippet_match, "Linux bash snippet not found in README Nightly section"
readme_snippet = snippet_match.group(1)

FAKE_GH_DOWNLOAD = """#!/usr/bin/env python3
import fnmatch, hashlib, os, pathlib, sys

args = sys.argv[1:]
if args[:2] != ["release", "download"]:
    sys.stderr.write("unexpected gh call: " + repr(args) + "\\n")
    sys.exit(2)
assert args[2] == os.environ["EXPECTED_TAG"], args
repo = None
patterns = []
i = 3
while i < len(args):
    if args[i] in ("-R", "--repo"):
        repo = args[i + 1]
        i += 2
    elif args[i] in ("-p", "--pattern"):
        patterns.append(args[i + 1])
        i += 2
    else:
        sys.stderr.write("unexpected gh download flag: " + repr(args[i]) + "\\n")
        sys.exit(2)
assert repo == "itrous/bsl-analyzer", args
assert patterns, f"expected -p/--pattern filters: {args}"
app_name = "bsl-analyzer-app-linux-amd64"
app_bytes = (
    "#!/usr/bin/env bash\\n"
    "echo invoked:$* >> \\"$APP_RUN_LOG\\"\\n"
    "echo 'bsl-analyzer 0.4.8'\\n"
).encode("utf-8")
good_hash = hashlib.sha256(app_bytes).hexdigest()
mode = os.environ["DOWNLOAD_MODE"]
written_bytes = app_bytes if mode != "corrupt" else app_bytes + b"#corrupt\\n"
if mode == "missing_line":
    cs = f"{good_hash}  other-binary\\n"
else:
    cs = f"{good_hash}  {app_name}\\n"
assets = {
    app_name: written_bytes,
    "checksums.txt": cs.encode("utf-8"),
}
matched = set()
for pattern in patterns:
    hits = [name for name in assets if fnmatch.fnmatchcase(name, pattern)]
    if not hits:
        sys.stderr.write(f"no release asset matched pattern {pattern!r}\\n")
        sys.exit(1)
    matched.update(hits)
for name in sorted(matched):
    pathlib.Path(name).write_bytes(assets[name])
"""

for mode, expect_ok in (("valid", True), ("corrupt", False), ("missing_line", False)):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        work_dir = directory / "empty"
        work_dir.mkdir()
        fake_bin = directory / "bin"
        fake_bin.mkdir()
        gh = fake_bin / "gh"
        gh.write_text(FAKE_GH_DOWNLOAD, encoding="utf-8")
        gh.chmod(0o755)
        run_log = directory / "app.log"
        env = os.environ.copy()
        env.update({
            "PATH": f"{fake_bin}:{env['PATH']}",
            "T": TAG,
            "EXPECTED_TAG": TAG,
            "DOWNLOAD_MODE": mode,
            "APP_RUN_LOG": str(run_log),
        })
        proc = subprocess.run(
            ["bash", "-c", readme_snippet],
            cwd=work_dir, env=env, capture_output=True, text=True, check=False,
        )
        assert (proc.returncode == 0) == expect_ok, f"README snippet mode={mode}: {proc}"
        if expect_ok:
            assert run_log.read_text(encoding="utf-8").splitlines() == ["invoked:--version"]
        else:
            assert not run_log.exists(), f"README snippet mode={mode} executed binary after checksum failure"

launcher_github = (root / "crates/bsl-launcher/src/provider/github.rs").read_text(encoding="utf-8")
assert "/releases/tags/v{}" in launcher_github and "/releases/download/v{}/{}" in launcher_github, \
    "launcher GitHub provider must keep v-prefixed stable tag URLs"

if publish_failures:
    raise AssertionError("Nightly publication contract failures:\n- " + "\n- ".join(publish_failures))

print(
    "PASS: Release triggers/concurrency/prepare/build/smoke/release wiring; "
    "nightly selection (push bypass, schedule ref, multi-page skip, stable skip, "
    "occupied-name, malformed-record and API/JSON failures); checkout/glibc/smoke/checksums "
    "gates; publication artifact set, pre-publish state, argv/notes/failure; "
    "macOS tag discovery excludes nightly-*; README Nightly snippet and launcher contract"
)
