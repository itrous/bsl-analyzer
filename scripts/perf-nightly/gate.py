"""The release gate (plan docs/plans/release-gate-graph-ready.md): a base tag
against a candidate commit on the ERP clone of the manifest, measured as the
release protocol measured it, and its noise calibration.

`gate` measures series A (pairs base/candidate in turn: graph readiness, the
resolve and sweep calls) and series B (the candidate with the references
tool), judges each Δ with `gate-noise.json` (except for the VK Cloud row),
checks the absolute ceilings and the byte equality of the answers. A run during which the
machine spent more than two cores on work outside the run does not count and is
measured again. `gate-calibrate` measures the base alone and writes
`gate-noise.json`, separate from the nightly `noise.json`.

The second base is `baseline.json`: the best confirmed value of each metric,
judged by `C > R·(1+ν)` on the full profile and protocol of the record. Memory
without a measured ν is held to the bar instead, and never counts as improved.
The VK Cloud row measures no ν at all: every record it holds is judged by the
bar the same way. A second round measures an improvement over it; neither the
gate nor the night writes the file. `record_night` measures develop against it
with the same runs.

The CPU time is observed against both bases and decides nothing. New features
buy no time and no memory: the sweep and the CHANGELOG enter no judgement.
"""

from __future__ import annotations

import fcntl
import glob
import json
import math
import os
import re
import shutil
import stat
import subprocess
import sys
import time
import uuid
from datetime import datetime

import corpus
import perf_nightly
import procs
import scenarios
import verdict
from clock import RealClock
from common import (
    HARNESS_SCHEMA, HERE, MISSING_REASONS, Data, HarnessError, git, median, read_json, repo_root, sha256_bytes,
    write_json,
)

GATE_SCHEMA = 1
CORPUS = "erp"
EXTRA_CORPORA = ("doc3", "crm")
SCENARIO = "mcp-graph"
TEMP = "cold"
# The calls and pauses of the release protocol, plus the Series-A fast-path calls
# guarded by `GATE_FAST_PATH_LIMITS_S`.
MODULE_REL = "src/cf/CommonModules/ОбщегоНазначения/Ext/Module.bsl"
SYMBOL_1 = "ОбщегоНазначения.ОбщийМодуль"
SYMBOL_2 = "ОбщегоНазначения.ЗначениеРеквизитаОбъекта"
EXTRA_RESOLVE = ("ЗначениеРеквизитаОбъекта", "ЗначениеРеквизит", "ОбщегоНазначения")
EXTRA_TOP = 50
METADATA_TREE_FILTER = "Справочник"
SUBSYSTEM_NAME = "СтандартныеПодсистемы"
NEIGHBORS_NODE_ID = "mdo/CommonModule/ОбщегоНазначения"
NEIGHBORS_EDGE_KIND = "subsystem_membership"
CALL_TIMEOUT_S = 1800.0
SWEEP_MAX_FILES = 5000
PAUSE_READY_S = 5.0
PAUSE_SETTLE_S = 10.0
PAUSE_SWEEP_S = 5.0
RUNS = 3
PRECONDITION_MEM_KB = 13 * 1024 * 1024
PRECONDITION_LOAD1 = 2.0
PRECONDITION_POLL_S = 5.0
PRECONDITION_SAMPLE_S = 1.0
PRECONDITION_LIVE_CORES = 0.5
BUSY_BUDGET_MIN = 60.0
# Minimum span over which `/proc/stat` (quantized to 1/CLK_TCK = 10 ms) gives a
# meaningful foreign-core rate: sub-half-second gaps like 3 ms `between_calls`
# turn a single kernel tick into >3 cores, and ~0.2 s `finish` teardown after
# SIGTERM sees kernel `exit_mmap` CPU whose PID has already left `/proc`.
LOAD_MIN_WINDOW_S = 0.5
# Sustained burst window for long stretches: rejects genuine multi-second
# foreign load inside a calm mean without discarding a clean run over a single
# 1 s tick/writeback spike under 30-core own load.
LOAD_SUSTAINED_S = 10.0
RESOLVE_ANSWERS = ("c-graph-resolve", *[f"c-graph-resolve-extra-{i}" for i in range(len(EXTRA_RESOLVE))],
                   "d-graph-resolve-3")
SWEEP_ANSWER = "f-diagnostics-workspace"
# The saved answer of a `resolve` or a sweep: one versioned record per answer.
ANSWER_SCHEMA = 1
ANSWER_KINDS = {**{name: "resolve" for name in RESOLVE_ANSWERS}, SWEEP_ANSWER: "sweep"}
# A source that could not answer: exactly `NameLookupResult::is_partial`.
ANSWER_GAP_STATES = ("not_ready", "failed")
ANSWER_GAP_REASON = "index_building"
LABEL_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*")
# The graph build marks of the daemon log that bound readiness, in their order.
PHASES = ("done", "validation", "published")
PHASE_RE = re.compile(r"^(\S+)\s.*graph build: (done|validation|published) elapsed_ms=(\d+)")
METRICS = {m.key: m for m in verdict.GATE_METRICS}
READY_ONLY_METRICS = ("graph_ready_s", "graph_ready_cpu_s")
REFS_METRICS = tuple(verdict.GATE_REFS_LIMITS_S)
BASELINE_SCHEMA = 1
BASELINE_PATH = os.path.join(HERE, "baseline.json")
VKCLOUD_BASELINE_NAME = "baseline-vkcloud.json"
EXTRA_KEYS = ("graph_ready_s", "graph_resolve_s", "diagnostics_workspace_s", "graph_ready_cpu_s", "hwm_kb")
EXTRA_DECISIVE = ("graph_ready_s", "graph_resolve_s", "diagnostics_workspace_s", "hwm_kb")
EVIDENCE_FIELDS = ("kind", "summary", "role", "series", "runs", "confirmation")
MEMORY_A_KEY = "hwm_A_kb"
HWM_METRIC = verdict.Metric("hwm_kb", "hwm_kb")
# Seconds per run of a record night with no earlier one on this profile: the
# longest held run of each series of the release gate of 2026-11-01.
RECORD_RUN_ESTIMATE_S = {"A": 319.58177912799874, "B": 401.89415255299537}
# The one binary of the noise a record lacks: a release that has the references tool.
RECORD_CALIBRATION_BASE = "v0.4.2"
# Burns its share of CPU seconds of its own and exits.
BURN_CODE = (
    "import sys, time\n"
    "end = float(sys.argv[1])\n"
    "while time.process_time() < end:\n"
    "    pass\n"
)
# A busy loop until killed: load outside the run.
SPIN_CODE = "while True:\n    pass\n"
# Sleeps, then becomes the server: the PID and the environment stay the same.
DELAY_CODE = (
    "import os, sys, time\n"
    "time.sleep(float(sys.argv[1]))\n"
    "os.execv(sys.argv[2], sys.argv[2:])\n"
)


class MachineBusy(Exception):
    """The budget for waiting on a quiet machine is spent."""


class WindowExhausted(Exception):
    """The next run would not end inside the window of the night."""


class Machine:
    """What the gate reads of the machine it measures on."""

    def __init__(self, proc_root: str = "/proc", sleep=time.sleep):
        self.proc_root = proc_root
        self.sleep = sleep

    def busy_s(self) -> float:
        return procs.machine_busy_s(self.proc_root)

    def quiet(self) -> dict:
        """The precondition of a run: enough memory and no load on start.

        After our own server exits, Linux `load1` decays over ~60 s even when
        the box is idle. When `load1` is above the bar and `/proc/stat` exists,
        check live busy cores over `PRECONDITION_SAMPLE_S` so a stale `load1`
        tail does not stall the next run while real foreign load still waits."""
        mem = _proc_field(os.path.join(self.proc_root, "meminfo"), "MemAvailable")
        mem_kb = int(mem.split()[0]) if mem else None
        load1 = procs.machine_load(self.proc_root)["load1"]
        mem_ok = mem_kb is not None and mem_kb >= PRECONDITION_MEM_KB
        load_ok = load1 is not None and load1 <= PRECONDITION_LOAD1
        live_cores = None
        if mem_ok and not load_ok and load1 is not None and os.path.isfile(os.path.join(self.proc_root, "stat")):
            try:
                before = self.busy_s()
                self.sleep(PRECONDITION_SAMPLE_S)
                after = self.busy_s()
                live_cores = max(0.0, after - before) / PRECONDITION_SAMPLE_S
                load_ok = live_cores <= PRECONDITION_LIVE_CORES
            except OSError:
                pass
        return {"ok": mem_ok and load_ok, "mem_available_kb": mem_kb, "load1": load1, "live_cores": live_cores}

    def fingerprint(self) -> dict:
        rustc = subprocess.run(["rustc", "-V"], capture_output=True, text=True, check=True).stdout.strip()
        return {
            "cpu_model": _proc_field(os.path.join(self.proc_root, "cpuinfo"), "model name"),
            # As `nproc`: the CPUs this process and the server it starts may run on.
            "nproc": len(os.sched_getaffinity(0)),
            "mem_total": perf_nightly.mem_total_gib(_proc_field(os.path.join(self.proc_root, "meminfo"),
                                                                 "MemTotal")),
            "kernel": os.uname().release,
            "rustc": rustc,
        }


def _proc_field(path: str, name: str) -> str | None:
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            if line.startswith(name):
                return line.split(":", 1)[1].strip()
    return None


def foreign_cores(busy_s: float, own_cpu_s: float, wall_s: float) -> float:
    """Cores the machine spent outside the run over its readiness window."""
    excess = busy_s - own_cpu_s
    if wall_s > 0:
        return excess / wall_s
    return math.inf if excess > 0 else 0.0


def interval_cores(busy0, own0, busy1, own1, dt: float) -> float | None:
    """Foreign cores of one span. A non-positive dt is not a rate and is not
    proof of cleanliness; a missing counter is not a zero."""
    if dt <= 0 or None in (busy0, own0, busy1, own1):
        return None
    return max(0.0, (busy1 - busy0) - (own1 - own0)) / dt


def _over_limit(rate: float | None, limit: float) -> bool:
    return rate is not None and rate > limit


def measure_window(name: str, probes: list[dict], origin: float, limit: float,
                   closed: bool) -> dict:
    """One window over the probes that fall in it, origin included.

    Spans shorter than `LOAD_MIN_WINDOW_S` are below `/proc/stat` tick
    resolution and stay unmeasured (`mean=None`, `max=None`, not contaminated).
    Longer windows judge the whole-window mean and, once the span reaches
    `LOAD_SUSTAINED_S`, every sliding interval of at least `LOAD_SUSTAINED_S`.
    """
    start = probes[0]
    last = probes[-1]
    end = last if closed else None
    error = next((p["error"] for p in probes if p.get("error")), None)
    ordered = [start]
    for probe in probes[1:]:
        dt = probe["t"] - ordered[-1]["t"]
        if dt < 0:
            error = error or "clock went backwards"
            ordered.append(probe)
            continue
        if dt == 0:
            continue
        ordered.append(probe)
    total_dt = last["t"] - start["t"]
    rates: list[float] = []
    mean = None
    if not error and total_dt >= LOAD_MIN_WINDOW_S:
        whole = interval_cores(start.get("busy_s"), start.get("own_cpu_s"), last.get("busy_s"),
                               last.get("own_cpu_s"), total_dt)
        if closed:
            mean = whole
        if total_dt >= LOAD_SUSTAINED_S:
            left = 0
            for right in range(1, len(ordered)):
                while left + 1 < right and ordered[right]["t"] - ordered[left + 1]["t"] >= LOAD_SUSTAINED_S:
                    left += 1
                dt = ordered[right]["t"] - ordered[left]["t"]
                if dt >= LOAD_SUSTAINED_S:
                    rate = interval_cores(ordered[left].get("busy_s"), ordered[left].get("own_cpu_s"),
                                          ordered[right].get("busy_s"), ordered[right].get("own_cpu_s"), dt)
                    if rate is not None:
                        rates.append(rate)
        elif whole is not None:
            rates.append(whole)
    contaminated = _over_limit(mean, limit) or any(_over_limit(rate, limit) for rate in rates)
    return {"name": name, "start_t": start["t"], "end_t": None if end is None else end["t"],
            "samples": len(rates), "mean": mean, "max": max(rates) if rates else None,
            "contaminated": contaminated, "error": error, "origin": origin}


class LoadWatch:
    """Windows of one attempt. Background probes only append; the controlling
    thread judges at boundaries and after the final probe."""

    def __init__(self, sampler, machine):
        self.sampler = sampler
        self.machine = machine
        self.closed: list[dict] = []
        self.open_name: str | None = None
        self.open_probe: dict | None = None
        self.origin: float | None = None
        self.contaminated = False
        self.measurement_error: str | None = None

    def begin(self) -> None:
        probe = self.sampler.probe()
        self.origin = probe["t"]
        self._open("graph_ready", probe)
        self._phase("graph_ready")

    def close_ready(self, probe: dict) -> None:
        self._close(self.open_name, probe)
        self._judge_new()

    def open_next(self, name: str, probe: dict) -> None:
        self._open(name, probe)
        self._phase(name)

    def enter_call(self, name: str) -> None:
        probe = self.sampler.probe()
        handoff = self._handoff(probe)
        self._close(self.open_name, probe)
        self._judge_new()
        self.raise_if_bad()
        self._open(name, handoff)
        self._phase(name)

    def leave_call(self, next_name: str) -> None:
        probe = self.sampler.probe()
        handoff = self._handoff(probe)
        self._close(self.open_name, probe)
        self._judge_new()
        self._open(next_name, handoff)
        self._phase(next_name)

    def ensure_finish(self) -> None:
        if self.origin is None or self.open_name == "finish":
            return
        try:
            probe = self.sampler.probe()
        except OSError as exc:
            self.measurement_error = self.measurement_error or str(exc)
            return
        if self.open_name:
            handoff = self._handoff(probe)
            self._close(self.open_name, probe)
            self._judge_new()
        else:
            handoff = probe
        self._open("finish", handoff)
        self._phase("finish")

    def close_final(self) -> None:
        self._note_errors()
        probes = self.sampler._probes
        if self.origin is None or not probes or self.open_name is None:
            return
        probe = probes[-1]
        if probe is self.open_probe:
            return
        self._close(self.open_name, probe)
        self._judge_new()

    def raise_if_bad(self) -> None:
        self._note_errors()
        if self.measurement_error:
            raise OSError(self.measurement_error)
        if self.contaminated:
            raise scenarios.NotHeld("foreign_load", self.detail())

    def _note_errors(self) -> None:
        if self.measurement_error:
            return
        for probe in self.sampler._probes:
            if probe.get("error"):
                self.measurement_error = probe["error"]
                return

    def detail(self) -> str:
        bad = [w for w in self.closed if w["contaminated"]]
        if not bad:
            return "foreign load"
        worst = max(bad, key=lambda w: w["max"] if w["max"] is not None else (w["mean"] or 0.0))
        rate = worst["max"] if worst["max"] is not None else worst["mean"]
        shown = f"{rate:.2f} " if rate is not None else ""
        return f"{worst['name']}: {shown}cores of foreign load"

    def export(self) -> list[dict]:
        rows = [self._public(w) for w in self.closed]
        if self.open_name and self.open_probe is not None and self.origin is not None:
            probes = self._between(self.open_probe, self.sampler._probes[-1])
            open_window = measure_window(self.open_name, probes, self.origin, verdict.GATE_FOREIGN_CORES,
                                         closed=False)
            rows.append(self._public(open_window))
        return rows

    def _handoff(self, probe: dict) -> dict:
        """A boundary with no elapsed time is not its own interval: the next
        window starts at the earlier probe, so the busy change merges forward."""
        if self.open_probe is not None and probe["t"] == self.open_probe["t"]:
            return self.open_probe
        return probe

    def _open(self, name: str, probe: dict) -> None:
        self.open_name = name
        self.open_probe = probe

    def _close(self, name: str | None, probe: dict) -> None:
        if name is None or self.open_probe is None or self.origin is None:
            return
        probes = self._between(self.open_probe, probe)
        self.closed.append(measure_window(name, probes, self.origin, verdict.GATE_FOREIGN_CORES, closed=True))
        self.open_name = None
        self.open_probe = None

    def _between(self, start: dict, end: dict) -> list[dict]:
        probes = self.sampler._probes
        try:
            i = probes.index(start)
            j = probes.index(end)
        except ValueError:
            return [start] if start is end else [start, end]
        if j < i:
            return [start, end]
        return probes[i:j + 1]

    def _judge_new(self) -> None:
        for window in self.closed:
            if window["contaminated"]:
                self.contaminated = True
            if window.get("error") and self.measurement_error is None:
                self.measurement_error = window["error"]

    def _phase(self, name: str | None) -> None:
        # The scripted machine charges the upcoming interval to this window.
        # A real machine never reads the attribute.
        setattr(self.machine, "phase", name)

    def _public(self, window: dict) -> dict:
        origin = self.origin if self.origin is not None else window["start_t"]
        end_t = window["end_t"]
        return {"name": window["name"], "start_s": window["start_t"] - origin,
                "end_s": None if end_t is None else end_t - origin, "samples": window["samples"],
                "foreign_cores_mean": window["mean"], "foreign_cores_max": window["max"],
                "contaminated": window["contaminated"]}


# -- source and noise ----------------------------------------------------------------


def check_source(data: Data, manifest_path: str | None = None) -> dict:
    """The ERP clone of the manifest, at its commit, with no tracked file changed."""
    manifest = corpus.load_manifest(manifest_path or data.path("corpora.toml"))
    entry = manifest["corpora"].get(CORPUS)
    if entry is None:
        raise HarnessError("manifest_invalid", f"no `{CORPUS}` corpus in the manifest")
    root = entry["source_repo"]
    if not os.path.isdir(root):
        raise HarnessError("source_mismatch", "the source clone is missing")
    if git("rev-parse", "HEAD", cwd=root, check=False) != entry["commit"]:
        raise HarnessError("source_mismatch", "the source clone is not at the manifest commit")
    if git("status", "--porcelain", "--untracked-files=no", cwd=root, check=False):
        raise HarnessError("source_mismatch", "tracked files of the source clone are changed")
    config = subprocess.run(["git", "show", f"HEAD:{corpus.CONFIG_NAME}"], cwd=root, capture_output=True)
    if config.returncode != 0:
        raise HarnessError("source_mismatch", f"the source clone has no committed {corpus.CONFIG_NAME}")
    return {"root": root, "commit": entry["commit"], "config_sha256": sha256_bytes(config.stdout)}


def fingerprint(machine, source: dict) -> dict:
    return {**machine.fingerprint(), "harness_schema": HARNESS_SCHEMA, "gate_schema": GATE_SCHEMA,
            "source_commit": source["commit"], "config_sha256": source["config_sha256"]}


def read_noise(data: Data) -> dict | None:
    path = data.path("gate-noise.json")
    return read_json(path) if os.path.isfile(path) else None


def noise_stale(noise: dict | None, print_: dict) -> str | None:
    if noise is None:
        return "no gate-noise.json"
    if noise.get("gate_schema") != GATE_SCHEMA:
        return "gate schema changed"
    return verdict.noise_stale(noise, {CORPUS: print_})


def noise_of(noise: dict, key: str) -> float | None:
    return verdict.lookup_noise(noise, CORPUS, SCENARIO, TEMP, key)


def calibrated_median(noise: dict, key: str) -> float | None:
    entry = (noise.get("entries") or {}).get(verdict.noise_key(CORPUS, SCENARIO, TEMP, key)) or {}
    return median(entry.get("medians") or [])


# -- builds -------------------------------------------------------------------------


def resolve_candidate(data: Data, spec: str) -> str:
    """The full SHA of a commit-ish of this repository, fetched into the build
    clone when the clone does not know it (a commit that was never pushed)."""
    sha = git("rev-parse", "--verify", f"{spec}^{{commit}}", cwd=repo_root())
    clone = data.path("build")
    # A substituted builder brings its own binaries and no clone.
    if os.path.isdir(os.path.join(clone, ".git")) and \
            not git("rev-parse", "--verify", "-q", f"{sha}^{{commit}}", cwd=clone, check=False):
        git("fetch", repo_root(), sha, cwd=clone)
    return sha


def build_pair(data: Data, base_tag: str, candidate: str | None, builder) -> tuple[dict, dict | None]:
    """(base, candidate) binaries; `builder(ref, label)` returns a binary path."""
    if not perf_nightly.TAG_RE.fullmatch(base_tag):
        raise HarnessError("base_invalid", f"{base_tag}: the base is a vX.Y.Z tag")
    cand_label = candidate if candidate and perf_nightly.TAG_RE.fullmatch(candidate) else "rc"
    if builder is not None:
        sha = resolve_candidate(data, candidate) if candidate else None
        base = perf_nightly.load_binary(builder(base_tag, base_tag))
        cand = perf_nightly.load_binary(builder(sha, cand_label)) if sha else None
        return base, cand
    os.makedirs(data.root, exist_ok=True)
    with open(data.path("build.lock"), "w") as lock:
        # Builds of other commands share the clone; wait for them, never check out under them.
        fcntl.flock(lock, fcntl.LOCK_EX)
        perf_nightly.build_clone(data)
        sha = resolve_candidate(data, candidate) if candidate else None
        base = perf_nightly.load_binary(perf_nightly.build_ref(data, base_tag)[0])
        cand = perf_nightly.load_binary(perf_nightly.build_ref(data, sha, cand_label)[0]) if sha else None
    return base, cand


# -- one run --------------------------------------------------------------------------


def _answer_body(result, key: str):
    """The body the key is taken from, and the value itself: the key may sit in
    the tool's own result or in the whole structured content. A malformed
    envelope reads as an absent body, never as a crash of the gate."""
    structured = result.get("structuredContent") if isinstance(result, dict) else None
    structured = structured if isinstance(structured, dict) else {}
    inner = structured.get("result")
    body = inner if isinstance(inner, dict) and key in inner else structured
    return body, body.get(key)


def _providers(body) -> list[dict]:
    """The (provider, state) pairs of an answer; an empty list means the answer
    names no sources and is not a measurement."""
    found = body.get("providers") if isinstance(body, dict) else None
    if not isinstance(found, list) or not found:
        return []
    if not all(isinstance(p, dict) and isinstance(p.get("provider"), str) and isinstance(p.get("state"), str)
               for p in found):
        return []
    return [{"provider": p["provider"], "state": p["state"]} for p in found]


def _completeness(result):
    """The envelope's completeness as (status, reason codes); the prose detail is
    dropped: a wording change is not a change of the answer. A malformed
    envelope reads as no completeness at all."""
    structured = result.get("structuredContent") if isinstance(result, dict) else None
    freshness = structured.get("freshness") if isinstance(structured, dict) else None
    found = freshness.get("completeness") if isinstance(freshness, dict) else None
    if not isinstance(found, dict):
        return None
    reasons = found.get("reasons")
    reasons = [r for r in (reasons if isinstance(reasons, list) else [])
               if isinstance(r, dict) and isinstance(r.get("code"), str)]
    return {"status": found.get("status"), "codes": sorted({r["code"] for r in reasons})}


def _answer_record(kind: str, key: str, result) -> dict:
    """One saved answer: the fields the criterion judges and nothing else. The
    session and binary facts (`revision`, `stale`, `build`, …) differ between
    base and candidate by construction."""
    body, value = _answer_body(result, key)
    record = {"schema": ANSWER_SCHEMA, "kind": kind, key: value}
    if kind == "sweep":
        return record
    record.update({"total": body.get("total"), "total_exact": body.get("total_exact"),
                   "truncated": body.get("truncated"),
                   "providers": sorted(_providers(body), key=lambda p: (p["provider"], p["state"])),
                   "completeness": _completeness(result)})
    return record


def _write_answer(run_dir: str, name: str, value) -> None:
    path = os.path.join(run_dir, "answers", f"{name}.json")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as fh:
        fh.write(json.dumps(value, sort_keys=True, ensure_ascii=False).encode("utf-8"))


def _spawn(code: str, args: list, env: dict):
    return subprocess.Popen([sys.executable, "-c", code, *map(str, args)], env=env,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def burn_count(burn_s: float, noise: dict | None) -> int:
    """Burners for X CPU seconds: each one's share fits into half the
    calibrated readiness, so it is done before the graph is."""
    ready = calibrated_median(noise, "graph_ready_s") if noise is not None else None
    return max(4, math.ceil(burn_s / (0.5 * ready))) if ready is not None and ready > 0 else 4


class _Live:
    """What one run started: the server, CPU burners of the run (they carry its
    marker) and spinners outside it (they do not)."""

    def __init__(self):
        self.server = None
        self.burners: list = []
        self.spinners: list = []

    def reap_burners(self, clock, sampler=None) -> float:
        """Wait for every burner to exit; their CPU from the kernel's own account.
        The wait4 total replaces the sampled part of that PID, it is not added
        on top of it."""
        fds = {}
        try:
            for proc in self.burners:
                fds.update(scenarios._pidfd(proc))
            if not clock.wait_exit(fds, scenarios.READY_TIMEOUT_S):
                raise scenarios.NotHeld("control_failed", "a CPU burner outlived readiness")
        finally:
            for fd in fds.values():
                os.close(fd)
        total = 0.0
        for proc in self.burners:
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
            accounted = usage.ru_utime + usage.ru_stime
            total += accounted
            if sampler is not None:
                sampler.credit_reaped(proc.pid, accounted)
        self.burners = []
        return total

    def stop_spinners(self) -> None:
        self.spinners = _kill(self.spinners)

    def close(self) -> None:
        self.spinners = _kill(self.spinners)
        self.burners = _kill(self.burners)


def _kill(processes: list) -> list:
    for proc in processes:
        if proc.poll() is None:
            proc.kill()
        proc.wait()
    return []


def _measure(ctx, series: str, ready_only: bool, controls: dict, machine, sampler, live: _Live,
             watch: LoadWatch, trace: procs.ResourceTrace | None = None,
             role: str = "candidate") -> None:
    m = ctx.out["metrics"]
    run_dir = ctx.run_dir
    extra = ("--enable-tool", "references") if series == "B" else ()
    prefix = ()
    if controls.get("control_start_delay_s"):
        prefix = (sys.executable, "-c", DELAY_CODE, str(controls["control_start_delay_s"]))
        ctx.applied.add("control_start_delay_s")
    busy_from = machine.busy_s()
    run = live.server = scenarios.McpRun(ctx, extra_args=extra, argv_prefix=prefix)
    if controls.get("control_burn_cpu_s"):
        k = controls["burners"]
        share = controls["control_burn_cpu_s"] / k
        live.burners = [_spawn(BURN_CODE, [share], ctx.env) for _ in range(k)]
        ctx.applied.add("control_burn_cpu_s")
    if controls.get("control_foreign_burn"):
        env = {key: value for key, value in ctx.env.items() if key != procs.MARKER}
        live.spinners = [_spawn(SPIN_CODE, [], env) for _ in range(controls["control_foreign_burn"])]
        ctx.applied.add("control_foreign_burn")
    watch.begin()
    run.start()
    if "graph" not in run.actions:
        raise scenarios.NotHeld("backend_failed", "the server has no graph tool")
    if series == "B" and not ready_only and "references" not in run.actions:
        raise scenarios.NotHeld("tool_missing", "the server has no references tool")

    def on_ready(backend: str) -> None:
        if backend != "graph":
            return
        m["graph_ready_s"] = ctx.clock.now() - run.spawned_at
        if trace is not None:
            trace.event("graph_ready")
        burned = 0.0
        exclude = [proc.pid for proc in live.burners]
        if live.burners:
            burned = live.reap_burners(ctx.clock, sampler)
        probe, own = sampler.ready_snapshot(exclude, burned)
        m["graph_ready_cpu_s"] = round(own, 3)
        m["foreign_cores"] = foreign_cores(probe["busy_s"] - busy_from, m["graph_ready_cpu_s"],
                                           m["graph_ready_s"])
        live.stop_spinners()
        watch.close_ready(probe)
        if m["foreign_cores"] > verdict.GATE_FOREIGN_CORES or watch.contaminated:
            detail = watch.detail() if watch.contaminated else f"{m['foreign_cores']:.2f} cores of foreign load"
            raise scenarios.NotHeld("foreign_load", detail)
        watch.raise_if_bad()
        watch.open_next("finish" if ready_only else "between_calls", probe)

    m["ready_s"] = run.wait_ready(on_ready)
    if "graph_ready_s" not in m:
        raise scenarios.NotHeld("backend_failed", "the graph never reported ready")
    if ready_only:
        return

    def call(name: str, tool: str, arguments: dict, answer: tuple | None = None, metric: str | None = None,
             last: bool = False):
        watch.enter_call(name)
        if trace is not None:
            trace.event("call_start", call_id=name)
        try:
            elapsed, result, error = run.tool(tool, arguments, CALL_TIMEOUT_S)
        except Exception:
            # The server went away during the call: its end is when that was seen.
            if trace is not None:
                trace.event("call_end", call_id=name, ok=False)
            try:
                watch.leave_call("between_calls")
            except OSError:
                pass
            raise
        ended = ctx.clock.now()
        if error is None:
            error = scenarios.check_tool_result(result, check_error=True)
        body = value = None
        if answer is not None and error is None:
            body, value = _answer_body(result, answer[2])
            # An answer without its list would make two missing answers compare equal.
            if not isinstance(value, list):
                error = f"no `{answer[2]}` list in the answer"
            elif answer[1] == "resolve" and not _providers(body):
                # The contract always names its sources; without them the answer
                # cannot tell a gap from a zero, so it is not an answer.
                error = "the answer names no providers"
        if trace is not None:
            trace.event("call_end", ended, call_id=name, ok=error is None)
        try:
            watch.leave_call("finish" if last else "between_calls")
        except OSError:
            pass
        ctx.call({"id": name, "elapsed": elapsed, "ok": error is None, "error": error})
        if error is not None:
            raise scenarios.NotHeld("call_failed", f"{name}: {error}")
        if metric is not None:
            m[metric] = elapsed
        if answer is not None:
            _write_answer(run_dir, answer[0], _answer_record(answer[1], answer[2], result))
        watch.raise_if_bad()

    ctx.clock.sleep(PAUSE_READY_S)
    if series == "B":
        call("references_1", "references", {"symbol": SYMBOL_1}, metric="references_1_s")
        ctx.clock.sleep(PAUSE_SETTLE_S)
        call("references_2_same", "references", {"symbol": SYMBOL_1}, metric="references_2_same_s")
        call("references_3_other", "references", {"symbol": SYMBOL_2}, metric="references_3_other_s", last=True)
        return
    call("symbol_info_1", "symbol_info", {"symbol": SYMBOL_1})
    call("graph_resolve", "graph", {"action": "resolve", "query": SYMBOL_1},
         ("c-graph-resolve", "resolve", "candidates"), "graph_resolve_s")
    for index, query in enumerate(EXTRA_RESOLVE):
        call(f"graph_resolve_extra_{index}", "graph", {"action": "resolve", "query": query, "top": EXTRA_TOP},
             (f"c-graph-resolve-extra-{index}", "resolve", "candidates"))
    if role == "candidate":
        # Candidate-only before `diagnostics_file` so `configuration_query` is still
        # cold and calibration / older base binaries (such as v0.4.2) are unaffected.
        call("metadata_tree", "metadata", {"action": "tree", "filter": METADATA_TREE_FILTER},
             metric="metadata_tree_s")
        call("metadata_subsystem", "metadata",
             {"action": "object", "object_type": "Подсистема", "object_name": SUBSYSTEM_NAME},
             metric="metadata_subsystem_s")
        call("graph_neighbors", "graph",
             {"action": "neighbors", "id": NEIGHBORS_NODE_ID, "dir": "in",
              "edge_kinds": [NEIGHBORS_EDGE_KIND]},
             metric="graph_neighbors_s")
    call("diagnostics_file", "diagnostics", {"action": "file", "path": MODULE_REL})
    ctx.clock.sleep(PAUSE_SETTLE_S)
    call("symbol_info_2_same", "symbol_info", {"symbol": SYMBOL_1})
    call("symbol_info_3_other", "symbol_info", {"symbol": SYMBOL_2})
    call("graph_resolve_2_same", "graph", {"action": "resolve", "query": SYMBOL_1})
    call("graph_resolve_3_other", "graph", {"action": "resolve", "query": SYMBOL_2},
         ("d-graph-resolve-3", "resolve", "candidates"))
    call("diagnostics_workspace", "diagnostics", {"action": "workspace", "max_files": SWEEP_MAX_FILES},
         (SWEEP_ANSWER, "sweep", "aggregates"), "diagnostics_workspace_s", last=True)
    ctx.clock.sleep(PAUSE_SWEEP_S)


def trace_phases(trace: procs.ResourceTrace, log_path: str | None) -> None:
    """Every graph build mark of the daemon log, repeated builds included, as a
    `phase` at the log line's own UTC time: the server shares no monotonic clock
    with the trace. A mark that is missing or unreadable is a loss of the trace,
    never stood in for by another time."""
    seen: set[str] = set()
    try:
        with open(log_path or "", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                found = PHASE_RE.match(scenarios.ANSI_RE.sub("", line))
                if found is None:
                    continue
                stamp, name, elapsed_ms = found.groups()
                seen.add(name)
                try:
                    when = datetime.fromisoformat(stamp)
                    wall_s = when.timestamp() if when.tzinfo is not None else None
                except ValueError:
                    wall_s = None
                if wall_s is None:
                    trace.loss(f"daemon.log: `{name}` mark without a UTC time: {stamp}")
                trace.phase(name, int(elapsed_ms), wall_s)
    except OSError as exc:
        trace.loss(f"daemon.log: {exc}")
    for name in PHASES:
        if name not in seen:
            trace.loss(f"daemon.log: no `{name}` mark")


def run_pass(ctx, series: str, ready_only: bool, *, record: dict, controls: dict | None = None,
             machine=None, trace: bool = False) -> dict:
    """One run of the gate on `ctx` (root = the ERP clone): series A or B,
    up to readiness only with `ready_only`. Writes and returns the run's
    record (`<run dir>/r.json`); `record` carries its identity (binary,
    fingerprint, k, runs). With `trace` the run also writes its resource
    series (`procs.TRACE_NAME`) and the record says how complete it is."""
    machine = machine or Machine()
    controls = controls or {}
    out = ctx.out
    out.setdefault("exit_code", None)
    load_before = procs.machine_load()
    started_at = verdict.now_iso()
    began = ctx.clock.now()
    sink = None
    if trace:
        sink = procs.ResourceTrace(os.path.join(ctx.run_dir, procs.TRACE_NAME), {
            "run_id": ctx.run_id, "binary_sha": record["binary"]["sha"], "role": record["role"],
            "series": series, "attempt": record["attempt"]}, ctx.clock)
    sampler = procs.Sampler(ctx.run_id, sink=sink)
    sampler.bind_load(ctx.clock, machine.busy_s)
    watch = LoadWatch(sampler, machine)
    live = _Live()
    try:
        _measure(ctx, series, ready_only, controls, machine, sampler, live, watch, sink,
                 role=record.get("role", "candidate"))
        out["held"], out["reason"] = True, None
    except scenarios.NotHeld as exc:
        out["held"], out["reason"] = False, exc.reason
        if exc.detail:
            ctx.error(f"{exc.reason}: {exc.detail}")
    except (OSError, HarnessError) as exc:
        out["held"], out["reason"] = False, "server_failed"
        ctx.error(f"harness: {type(exc).__name__}: {exc}")
    finally:
        try:
            watch.ensure_finish()
        except OSError as exc:
            watch.measurement_error = watch.measurement_error or str(exc)
        live.close()
        if live.server is not None:
            scenarios.stop_mcp(ctx, [live.server], sampler)
        sampled = sampler.stop()
        watch.close_final()
        out["metrics"].update(hwm_kb=sampled["hwm_kb"], rss_peak_kb=sampled["rss_peak_kb"],
                              cpu_s=sampled["cpu_s"])
    if watch.measurement_error and out.get("reason") is None:
        out["held"], out["reason"] = False, "server_failed"
        ctx.error(f"harness: OSError: {watch.measurement_error}")
    elif watch.contaminated and out.get("reason") is None:
        out["held"], out["reason"] = False, "foreign_load"
        ctx.error(f"foreign_load: {watch.detail()}")
    else:
        if watch.contaminated and out.get("reason") != "foreign_load":
            ctx.error(f"foreign_load: {watch.detail()}")
        if watch.measurement_error and out.get("reason") != "server_failed":
            ctx.error(f"load measurement failed: {watch.measurement_error}")
    try:
        final = procs.stop(ctx.run_id, ctx.clock)
    finally:
        if sink is not None:
            trace_phases(sink, ctx.env.get("BSL_MCP_DAEMON_LOG"))
            traced = sink.finish()
    found = {**record, "schema": HARNESS_SCHEMA, "run_id": ctx.run_id, "series": series,
             "metrics": out["metrics"], "calls": out["calls"], "errors": list(out["errors"]),
             "held": out["held"], "reason": out["reason"], "exit_code": out.get("exit_code"),
             "controls": {name: controls[name] for name in sorted(ctx.applied)} or None,
             "load_before": load_before, "load_after": procs.machine_load(), "started_at": started_at,
             "duration_s": ctx.clock.now() - began, "stop": {"first": out.get("stop"), "final": final},
             "load_windows": watch.export(), "load_contaminated": watch.contaminated}
    if sink is not None:
        found["resource_trace"] = traced
    if final["left"]:
        found.update(held=False, reason="stop_incomplete")
        found["errors"].append(f"stop_incomplete: {len(final['left'])} tracked process(es) survive")
    # The graph cache of a cold run is gigabytes and is never read again.
    shutil.rmtree(os.path.join(ctx.run_dir, "cache"), ignore_errors=True)
    write_json(os.path.join(ctx.run_dir, "r.json"), found)
    return found


# -- a sequence of runs ---------------------------------------------------------------


class Runner:
    """Runs in their order, each after the quiet-machine precondition; a run
    with foreign load is measured again in its place. Waiting and the runs
    that did not count share one budget. `fits(series)`, when given, says
    whether a run of the series still ends inside a window; it is asked while
    the machine is waited for and after that, and a run that does not fit never
    starts."""

    def __init__(self, clock, machine, source: dict, print_: dict, budget_min: float, fits=None,
                 trace: bool = False, budget_s: float | None = None):
        self.clock = clock
        self.machine = machine
        self.source = source
        self.print = print_
        self.budget_s = budget_min * 60.0 if budget_s is None else budget_s
        self.spent_s = 0.0
        self.launches: list[dict] = []
        self.fits = fits
        self.trace = trace

    def check_window(self, series: str) -> None:
        if self.fits is not None and not self.fits(series):
            raise WindowExhausted()

    def wait_quiet(self, series: str) -> None:
        while not self.machine.quiet()["ok"]:
            if self.spent_s >= self.budget_s:
                raise MachineBusy()
            self.check_window(series)
            self.clock.sleep(PRECONDITION_POLL_S)
            self.spent_s += PRECONDITION_POLL_S
        self.check_window(series)

    def run(self, run_dir: str, binary: dict, role: str, series: str, k: int, ready_only: bool,
            controls: dict, record_path: str | None = None) -> dict:
        attempt = 0
        while True:
            self.wait_quiet(series)
            if self.source.get("snapshot_meta") is not None:
                corpus.verify_snapshot(self.source["root"], self.source["snapshot_meta"], "builtin")
            attempt += 1
            this_dir = run_dir if attempt == 1 else f"{run_dir}.{attempt}"
            shutil.rmtree(this_dir, ignore_errors=True)
            os.makedirs(this_dir)
            run_id = f"gate-{binary['label']}-{binary['sha'][:12]}-{os.path.basename(this_dir)}-" \
                     f"{uuid.uuid4().hex[:8]}"
            env = procs.child_env(run_id, None, {"BSL_CACHE_DIR": os.path.join(this_dir, "cache"),
                                                 "BSL_MCP_DAEMON_LOG": os.path.join(this_dir, "daemon.log")})
            ctx = scenarios.Ctx(binary=binary["path"], root=self.source["root"], snap=self.source["root"],
                                env=env, run_dir=this_dir, run_id=run_id, clock=self.clock, points={},
                                snap_meta={})
            identity = {"binary": {"label": binary["label"], "sha": binary["sha"], "sha256": binary["sha256"]},
                        "role": role, "k": k, "runs": RUNS, "attempt": attempt, "env_fingerprint": self.print,
                        "corpus": {"id": self.source.get("id", CORPUS), "commit": self.source["commit"]},
                        "temp": TEMP}
            record = run_pass(ctx, series, ready_only, record=identity, controls=controls, machine=self.machine,
                              trace=self.trace)
            self.launches.append({"run": os.path.basename(this_dir), "dir": this_dir, "role": role,
                                  "series": series, "k": k, "held": record["held"], "reason": record["reason"],
                                  "foreign_cores": record["metrics"].get("foreign_cores"),
                                  "load_windows": record.get("load_windows"),
                                  "load_contaminated": record.get("load_contaminated")})
            if record["reason"] != "foreign_load":
                if record_path is not None:
                    write_json(record_path, record)
                return record
            self.spent_s += record["duration_s"]
            if self.spent_s >= self.budget_s:
                raise MachineBusy()


# -- judging --------------------------------------------------------------------------


def side(records: list, metric) -> tuple[str, float | None]:
    """`verdict.side`, except that a side cut short (`machine_busy`) which
    already holds a failed run is `failed`, not `missing`."""
    state, value = verdict.side(records, metric)
    if state == "missing" and any(not r["held"] and r.get("reason") not in MISSING_REASONS for r in records):
        return "failed", None
    return state, value


def side_outcome(base: str, cand: str) -> str | None:
    """The states of both sides, mapped by the gate itself: a failed or invalid
    candidate blocks; any other side that is not valid leaves no decision."""
    if cand in ("failed", "invalid"):
        return "block"
    if base != "valid" or cand != "valid":
        return "incomplete"
    return None


def _delta(base: float, cand: float) -> float:
    if base:
        # Not `cand / base - 1`: 42 / 40 - 1 rounds above 0.05 and an exact +5 % would block.
        return (cand - base) / base
    return 0.0 if cand == base else math.inf


# Work metrics whose growth over their limit is forgiven where the wall time fell by more.
TRADED_METRICS = ("graph_resolve_s", "diagnostics_workspace_s")


def repaid_outcome(delta: float, wall_delta: float | None) -> tuple[str, str]:
    """What becomes of a block of a work metric, whichever limit it passed. It
    stays unless the wall time of the same comparison fell by at least as much:
    the machine has idle cores, the user waits for the wall."""
    if wall_delta is not None and -wall_delta >= delta:
        return "ok", "growth_traded"
    return "block", "growth_not_repaid"


def traded_outcome(key: str, delta: float, wall_delta: float | None, noise: float | None) -> tuple[str, str | None]:
    """Outcome and the ground of the rule for a work metric of `TRADED_METRICS`
    against the previous release. The noise of the metric is held to the bar as
    for any work metric."""
    outcome = verdict.gate_outcome(key, delta, noise)
    return (outcome, None) if outcome != "block" else repaid_outcome(delta, wall_delta)


def observation_row(key: str, base: list, cand: list, noise: dict | None) -> dict:
    """The numbers of an observed metric against the previous release. What is
    missing is told in the row and leaves the gate as it is."""
    b_state, b_value = side(base, METRICS[key])
    c_state, c_value = side(cand, METRICS[key])
    missing = [f"{name}: {state}" for name, state in (("base", b_state), ("candidate", c_state)) if state != "valid"]
    nu = noise_of(noise, key) if noise is not None else None
    reason = missing + (["no_noise"] if noise is not None and nu is None else [])
    return {"metric": key, "kind": "observation", "base": {"state": b_state, "value": b_value},
            "candidate": {"state": c_state, "value": c_value},
            "delta": None if missing else _delta(b_value, c_value), "noise": nu, "limit": None,
            "outcome": "observation", "reason": "; ".join(reason) or None}


def rule_rows(base: list, cand: list, noise: dict | None, ready_only: bool) -> list[dict]:
    """No calibration for VK Cloud means zero assumed noise, not a measured zero."""
    keys = READY_ONLY_METRICS if ready_only else (*verdict.GATE_WALL, *verdict.GATE_OBSERVED, *verdict.GATE_DECISIVE)
    rows = []
    wall_delta = None
    for key in keys:
        if key in verdict.GATE_OBSERVED:
            rows.append(observation_row(key, base, cand, noise))
            continue
        metric = METRICS[key]
        b_state, b_value = side(base, metric)
        c_state, c_value = side(cand, metric)
        nu = noise_of(noise, key) if noise is not None else None
        wall = key in verdict.GATE_WALL
        row = {"metric": key, "kind": "wall" if wall else "decisive",
               "base": {"state": b_state, "value": b_value}, "candidate": {"state": c_state, "value": c_value},
               "delta": None, "noise": nu,
               "limit": max(verdict.GATE_BAR, nu) if wall and nu is not None else verdict.GATE_BAR}
        outcome = side_outcome(b_state, c_state)
        if outcome is None:
            row["delta"] = _delta(b_value, c_value)
            rule_nu = 0.0 if noise is None else nu
            if key in TRADED_METRICS:
                outcome, row["basis"] = traded_outcome(key, row["delta"], wall_delta, rule_nu)
                row["wall_delta"] = wall_delta
            else:
                outcome = verdict.gate_outcome(key, row["delta"], rule_nu)
        if wall:
            wall_delta = row["delta"]
        row["outcome"] = outcome
        rows.append(row)
    return rows


def confirm_row(row: dict, base: list, cand: list) -> None:
    metric = METRICS[row["metric"]]
    b_state, b_value = side(base, metric)
    c_state, c_value = side(cand, metric)
    row["confirm"] = {"base": {"state": b_state, "value": b_value},
                      "candidate": {"state": c_state, "value": c_value}, "delta": None}
    outcome = side_outcome(b_state, c_state)
    if outcome is None:
        row["confirm"]["delta"] = _delta(b_value, c_value)
        outcome = verdict.gate_outcome(row["metric"], row["delta"], row["noise"], row["confirm"]["delta"])
    row["outcome"] = outcome


def _pick_worst(states: list[str]) -> str:
    return next((s for s in ("failed", "invalid", "missing", "n/a") if s in states), "valid")


def _worst_state(groups: list[list], metric) -> str:
    return _pick_worst([side(records, metric)[0] for records in groups])


def peak(groups: list[list]) -> tuple[str, float | None]:
    """(state, value) of the peak memory over the given series taken together."""
    state = _worst_state(groups, HWM_METRIC)
    return state, max(r["metrics"]["hwm_kb"] for records in groups for r in records) if state == "valid" else None


def _ceiling(key: str, groups: list[list], value: float | None, limit: float,
             state: str | None = None) -> dict:
    """`value` is what the held runs measured. Above the limit it blocks whatever
    the other runs did: a round that did not finish cannot erase a measured excess."""
    if state is None:
        state = _worst_state(groups, verdict.Metric(key, key))
    if value is not None and value > limit:
        return {"metric": key, "kind": "ceiling", "limit": limit, "candidate": {"state": "valid", "value": value},
                "outcome": "block"}
    return {"metric": key, "kind": "ceiling", "limit": limit,
            "candidate": {"state": state, "value": value if state == "valid" else None},
            "outcome": side_outcome("valid", state) or "ok"}


def ceiling_rows(series_a: list, series_b: list, confirm: tuple[list, list] | None = None) -> list[dict]:
    """Peak memory over every run of the candidate; Series-B references and
    Series-A fast-path calls over their worst round median, since the medians of
    two rounds do not mix."""
    groups_a = [series_a] + ([confirm[0]] if confirm else [])
    groups_b = [series_b] + ([confirm[1]] if confirm else [])
    groups = groups_a + groups_b
    peaks = [r["metrics"].get("hwm_kb") for records in groups for r in records if r["held"]]
    rows = [_ceiling("hwm_kb", groups, max(filter(verdict._number, peaks), default=None), verdict.GATE_HWM_LIMIT_KB)]
    for key, limit in verdict.GATE_REFS_LIMITS_S.items():
        medians = [side(b, verdict.Metric(key, key))[1] for b in groups_b]
        rows.append(_ceiling(key, groups_b, max((m for m in medians if m is not None), default=None), limit))
    for key, limit in verdict.GATE_FAST_PATH_LIMITS_S.items():
        metric = verdict.Metric(key, key)
        states, medians = [], []
        for a in groups_a:
            state, value = side(a, metric)
            # Missing fast-path keys in held runs (e.g. older harness records)
            # stay `missing` (`incomplete`), while present non-numeric values still block.
            if state == "invalid" and all(r["held"] for r in a) and not any(
                key in (r.get("metrics") or {}) and not verdict._number((r.get("metrics") or {})[key])
                for r in a
            ):
                state = "missing"
            states.append(state)
            if value is not None:
                medians.append(value)
        rows.append(_ceiling(key, groups_a, max(medians, default=None), limit, state=_pick_worst(states)))
    return rows


def _load_answer(run_dir: str, name: str) -> dict | None:
    """The saved record of one answer, or None when the run has no file for it.
    Another shape is refused: a bare list compared with a record would be a
    silent mismatch of the writer and the reader."""
    path = os.path.join(run_dir, "answers", f"{name}.json")
    if not os.path.isfile(path):
        return None
    with open(path, "rb") as fh:
        try:
            record = json.loads(fh.read())
        except ValueError as exc:
            raise HarnessError("answers_schema", f"{path}: {exc}") from None
    kind = ANSWER_KINDS.get(name)
    if not isinstance(record, dict) or record.get("schema") != ANSWER_SCHEMA or record.get("kind") != kind:
        raise HarnessError("answers_schema", f"{path}: not a schema {ANSWER_SCHEMA} `{kind}` record")
    return record


def _aggregates(record: dict | None) -> dict:
    items = (record or {}).get("aggregates") or []
    return {str(a.get("code")): {"count": a.get("count"), "files_affected": a.get("files_affected"),
                                 "severity": a.get("severity")}
            for a in items if isinstance(a, dict)}


def _sweep_delta(base: dict | None, cand: dict | None) -> dict:
    """The sweep of the candidate against the base, by diagnostic code. Only
    reported: the correctness of diagnostics is the project's tests and the
    CHANGELOG, the gate judges time and memory."""
    left, right = _aggregates(base), _aggregates(cand)
    return {
        "new": [{"code": code, "count": right[code]["count"], "files_affected": right[code]["files_affected"]}
                for code in sorted(right.keys() - left.keys())],
        "vanished": [{"code": code, "count": left[code]["count"], "files_affected": left[code]["files_affected"]}
                     for code in sorted(left.keys() - right.keys())],
        "changed": [{"code": code, "base": left[code], "candidate": right[code]}
                    for code in sorted(left.keys() & right.keys()) if left[code] != right[code]],
    }


def _gap(record: dict | None) -> list[dict]:
    """The sources a `resolve` record could not consult, as (provider, state):
    a provider `not_ready`/`failed`, or, when no provider names the gap, the
    reason code that says the same."""
    if record is None:
        return []
    gaps = [{"provider": p["provider"], "state": p["state"]}
            for p in record.get("providers") or [] if p.get("state") in ANSWER_GAP_STATES]
    if not gaps and ANSWER_GAP_REASON in ((record.get("completeness") or {}).get("codes") or []):
        gaps.append({"provider": None, "state": ANSWER_GAP_REASON})
    return gaps


def compare_answers(pairs: list[tuple[dict, dict]]) -> dict:
    """Record equality of every resolve answer of each pair (base, candidate) of
    launches that held, and the control that the answers can differ at all: the
    first candidate run has two different non-empty extra resolves (`control`
    None: no candidate run held, the control was not made). An answer whose
    source did not answer is not compared: it is named in `unconsulted` and it
    neither blocks nor passes, since a gap is not a difference. The sweep
    aggregates do not decide: they are listed as new, vanished and changed
    codes."""
    compared, unconsulted, sweep = [], [], {"new": [], "vanished": [], "changed": []}
    for base, cand in pairs:
        if not (base["held"] and cand["held"]):
            continue
        differ, gaps = [], []
        for name in RESOLVE_ANSWERS:
            left, right = _load_answer(base["dir"], name), _load_answer(cand["dir"], name)
            if (left is None) != (right is None):
                # A record on one side only is a difference, not a gap.
                differ.append(name)
                continue
            if left is None:
                continue
            base_gap, cand_gap = _gap(left), _gap(right)
            if base_gap or cand_gap:
                gaps.append({"answer": name, "base": base_gap, "candidate": cand_gap})
                continue
            if left != right:
                differ.append(name)
        pair = f"{base['run']}/{cand['run']}"
        unconsulted += [{"pair": pair, **gap} for gap in gaps]
        delta = _sweep_delta(_load_answer(base["dir"], SWEEP_ANSWER), _load_answer(cand["dir"], SWEEP_ANSWER))
        for kind, items in delta.items():
            # A code whose values differ between pairs keeps a row per value: the spread is not hidden.
            sweep[kind] += [i for i in items if i not in sweep[kind]]
        compared.append({"pair": pair, "differ": differ, "unconsulted": gaps,
                         **{kind: [i["code"] for i in items] for kind, items in delta.items()}})
    first = next((cand for _, cand in pairs if cand["held"]), None)
    control = None
    if first is not None:
        a = _load_answer(first["dir"], "c-graph-resolve-extra-0") or {}
        b = _load_answer(first["dir"], "c-graph-resolve-extra-1") or {}
        control = bool(a.get("candidates") and b.get("candidates") and a != b)
    if any(p["differ"] for p in compared):
        outcome = "block"
    elif not compared or not control or unconsulted:
        outcome = "incomplete"
    else:
        outcome = "ok"
    return {"pairs": compared, "control": control, "unconsulted": unconsulted, "outcome": outcome,
            **{f"{kind}_codes": sorted(sweep[kind], key=lambda i: i["code"]) for kind in sweep}}


# -- the record ------------------------------------------------------------------------


def measured_protocol() -> dict:
    """The part of the protocol that decides whether a run compares with a record."""
    return {"corpus": CORPUS, "scenario": SCENARIO, "runs": RUNS, "symbols": [SYMBOL_1, SYMBOL_2],
            "module": MODULE_REL, "extra_resolve": list(EXTRA_RESOLVE), "extra_top": EXTRA_TOP,
            "fast_path_calls": {
                "metadata_tree_filter": METADATA_TREE_FILTER,
                "subsystem_name": SUBSYSTEM_NAME,
                "neighbors_node_id": NEIGHBORS_NODE_ID,
                "neighbors_edge_kind": NEIGHBORS_EDGE_KIND,
            },
            "sweep_max_files": SWEEP_MAX_FILES, "pauses_s": [PAUSE_READY_S, PAUSE_SETTLE_S, PAUSE_SWEEP_S],
            "call_timeout_s": CALL_TIMEOUT_S, "temp": TEMP, "build": "release"}


def _same_json_value(left, right) -> bool:
    if type(left) is not type(right):
        return False
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(_same_json_value(left[k], right[k]) for k in left)
    if isinstance(left, list):
        return len(left) == len(right) and all(_same_json_value(a, b) for a, b in zip(left, right))
    return left == right


def _differing(expected: dict, measured: dict, strict: bool = False) -> list[str]:
    if not strict:
        return sorted(k for k in expected.keys() | measured.keys() if expected.get(k) != measured.get(k))
    return sorted(k for k in expected.keys() | measured.keys()
                  if k not in expected or k not in measured or not _same_json_value(expected[k], measured[k]))


_RECORD_PROFILE_IGNORED = frozenset({"kernel", "rustc"})


def _record_profile_differing(expected: dict, measured: dict, strict: bool = False) -> list[str]:
    return _differing({k: v for k, v in expected.items() if k not in _RECORD_PROFILE_IGNORED},
                      {k: v for k, v in measured.items() if k not in _RECORD_PROFILE_IGNORED}, strict)


def _text(value) -> bool:
    return isinstance(value, str) and bool(value)


def _finite_number(value) -> bool:
    if not verdict._number(value):
        return False
    try:
        return math.isfinite(value)
    except (OverflowError, TypeError):
        return False


def _read_baseline_file(path: str) -> bytes:
    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(path, flags)
    except OSError:
        raise
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise OSError("the baseline is not a regular file")
        chunks = []
        size = 0
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            size += len(chunk)
            if size > 64 << 20:
                raise OSError("the baseline is too large")
            chunks.append(chunk)
        return b"".join(chunks)
    except OSError:
        raise
    finally:
        os.close(fd)


def noise_value(noise) -> float | None:
    """The tolerance of a `noise` object; anything but a finite number ≥ 0 is none."""
    value = noise.get("value") if isinstance(noise, dict) else None
    return value if _finite_number(value) and value >= 0 else None


def noise_absent(noise) -> bool:
    """No tolerance was given at all: no object, no `value` or a null one. A given
    one that `noise_value` refuses is something else: a broken record."""
    return noise is None or (isinstance(noise, dict) and noise.get("value") is None)


class Baseline:
    """`baseline.json`, read once per run. What is wrong with it is a named
    reason of the record, never an exception: the old rule still gets judged."""

    def __init__(self, path: str):
        self.path = path
        # The cloud row carries its mark in the basename, the same mark the
        # gate's own noise step reads: one file, one identification.
        self.cloud = os.path.basename(path) == VKCLOUD_BASELINE_NAME
        self.absent = False
        self.sha256 = None
        self.profile: dict = {}
        self.protocol: dict = {}
        self.metrics: dict = {}
        self.reasons: list[str] = []
        try:
            raw = _read_baseline_file(path)
        except FileNotFoundError:
            self.absent = not os.path.lexists(path)
            self.reasons.append("baseline_missing")
            return
        except OSError:
            self.reasons.append("baseline_missing")
            return
        self.sha256 = sha256_bytes(raw)
        try:
            doc = json.loads(raw)
        except (ValueError, RecursionError):
            self.reasons.append("baseline_invalid:not_json")
            return
        # `True` and `1.0` equal 1 in Python, and neither is a known schema.
        if not isinstance(doc, dict) or type(doc.get("schema")) is not int or doc["schema"] != BASELINE_SCHEMA:
            self.reasons.append("baseline_invalid:schema")
            return
        for part in ("profile", "protocol", "metrics"):
            if not isinstance(doc.get(part), dict) or not doc[part]:
                self.reasons.append(f"baseline_invalid:{part}")
        if self.reasons:
            return
        self.profile, self.protocol, self.metrics = doc["profile"], doc["protocol"], doc["metrics"]
        self.reasons += [f"baseline_invalid:{key}" for key in self.metrics if key not in verdict.GATE_RECORD]

    def invalid(self, key: str) -> str | None:
        """Why this entry, whatever its tolerance, is not a record of its metric."""
        entry = self.metrics.get(key)
        unit, aggregate = verdict.GATE_RECORD[key]
        if not isinstance(entry, dict):
            return f"baseline_invalid:{key}"
        value = entry.get("value")
        evidence = entry.get("evidence")
        if not _finite_number(value) or value <= 0 \
                or entry.get("unit") != unit or entry.get("aggregate") != aggregate \
                or not _text(entry.get("record_sha")) or not _text(entry.get("measured_at")) \
                or not isinstance(evidence, dict) or any(field not in evidence for field in EVIDENCE_FIELDS):
            return f"baseline_invalid:{key}"
        return None

    def problem(self, key: str) -> str | None:
        """Why this record cannot judge its metric. Memory without a measured
        tolerance still can: `record_row` holds it to the bar. The cloud row
        does not require a measured tolerance, but rejects a malformed one."""
        invalid = self.invalid(key)
        if invalid:
            return invalid
        noise = self.metrics[key].get("noise")
        if noise_value(noise) is not None or ((self.cloud or key == HWM_METRIC.key) and noise_absent(noise)):
            return None
        return f"record_no_noise:{key}"

    def incomparable(self, print_: dict | None, measured: dict | None = None,
                     strict: bool = False) -> list[str]:
        """The reasons no number of this measurement compares with any record."""
        reasons = list(self.reasons)
        if self.profile and print_ is not None:
            diff = _record_profile_differing(self.profile, print_, strict)
            reasons += [f"record_profile_mismatch:{','.join(diff)}"] if diff else []
        if self.protocol:
            diff = _differing(self.protocol, measured if measured is not None else measured_protocol(), strict)
            reasons += [f"record_protocol_mismatch:{','.join(diff)}"] if diff else []
        return reasons


def baseline_path(args) -> str:
    return getattr(args, "baseline", None) or BASELINE_PATH


def new_round() -> dict:
    """The runs of one round apart, so that no median mixes two rounds."""
    return {"base": [], "candidate": [], "B": [], "names": {"base": [], "candidate": [], "B": []}}


def _round_side(key: str, round_: dict) -> tuple[str, float | None]:
    aggregate = verdict.GATE_RECORD[key][1]
    if aggregate == "max_A":
        return peak([round_["candidate"]])
    return side(round_["candidate" if aggregate == "median_A" else "B"], verdict.Metric(key, key))


def _worst_cell(cells: list[dict]) -> dict:
    rank = {"ok": 0, "incomplete": 1, "block": 2}
    return max(cells, key=lambda c: (rank[c["outcome"]], -math.inf if c["delta"] is None else c["delta"]))


def _record_wall_delta(baseline: Baseline, round_: dict) -> float | None:
    """The wall of this round against its own record; None where that is no comparison."""
    key = verdict.GATE_WALL[0]
    state, value = _round_side(key, round_)
    return _delta(baseline.metrics[key]["value"], value) if state == "valid" and not baseline.problem(key) else None


def _observed_record_row(row: dict, baseline: Baseline, incomparable: list[str], rounds: list[dict]) -> dict:
    """An observed metric against its record: what can be shown of it over the
    rounds, the largest value on top. Whatever is wrong with its entry or its noise
    is told in the row and leaves the record as it is."""
    key = row["metric"]
    invalid = "; ".join(incomparable) or baseline.invalid(key)
    for round_ in rounds:
        state, value = _round_side(key, round_)
        row["rounds"].append({"candidate": {"state": state, "value": value}, "improved": False, "outcome": "observation",
                              "delta": _delta(row["record"]["value"], value) if state == "valid" and not invalid else None})
    measured = [c for c in row["rounds"] if c["candidate"]["state"] == "valid"]
    top = max(measured, key=lambda c: c["candidate"]["value"], default=row["rounds"][0] if row["rounds"] else None)
    if top is not None:
        row.update(candidate=top["candidate"], delta=top["delta"])
    reasons = [invalid or baseline.problem(key), None if measured else f"record_missing:{key}"]
    row.update(outcome="observation", reason="; ".join(r for r in reasons if r) or None)
    return row


def record_row(key: str, baseline: Baseline, incomparable: list[str], rounds: list[dict]) -> dict:
    """One record metric over the rounds: each round is compared on its own and
    the row is the worst of them, so a later round cannot erase a block, and a wall
    that repaid the growth in one round repays nothing in another."""
    unit, aggregate = verdict.GATE_RECORD[key]
    entry = baseline.metrics.get(key)
    entry = entry if isinstance(entry, dict) else {}
    nu = noise_value(entry.get("noise"))
    row = {"metric": key, "kind": "record", "unit": unit, "aggregate": aggregate,
           "record": {"value": entry.get("value"), "sha": entry.get("record_sha"),
                      "measured_at": entry.get("measured_at"), "evidence": entry.get("evidence")},
           "candidate": {"state": None, "value": None}, "delta": None, "noise": nu, "limit": None, "limit_basis": None,
           "outcome": "incomplete", "reason": None, "rounds": []}
    if key in verdict.GATE_OBSERVED:
        return _observed_record_row(row, baseline, incomparable, rounds)
    blocked = "; ".join(incomparable) or baseline.problem(key)
    if blocked:
        row["reason"] = blocked
        return row
    record = entry["value"]
    # The bar is a margin, not a measured noise: `noise` stays null and nothing counts as improved.
    margin = verdict.GATE_BAR if nu is None else nu
    row.update(limit=verdict.record_limit(record, margin), limit_basis="bar_no_noise" if nu is None else "noise")
    for round_ in rounds:
        state, value = _round_side(key, round_)
        cell = {"candidate": {"state": state, "value": value}, "delta": None, "improved": False,
                "outcome": side_outcome("valid", state)}
        if cell["outcome"] is None:
            cell["delta"] = _delta(record, value)
            cell["outcome"] = verdict.record_outcome(value, record, margin)
            cell["improved"] = nu is not None and verdict.record_improved(value, record, nu)
            if key in TRADED_METRICS:
                cell["wall_delta"] = _record_wall_delta(baseline, round_)
                if cell["outcome"] == "block":
                    cell["outcome"], cell["basis"] = repaid_outcome(cell["delta"], cell["wall_delta"])
        row["rounds"].append(cell)
    if not row["rounds"]:
        row["reason"] = f"record_missing:{key}"
        return row
    worst = _worst_cell(row["rounds"])
    row.update(candidate=worst["candidate"], delta=worst["delta"], outcome=worst["outcome"],
               basis=worst.get("basis"), wall_delta=worst.get("wall_delta"))
    if row["outcome"] == "incomplete":
        row["reason"] = f"record_missing:{key}"
    return row


def _unique(items: list[str]) -> list[str]:
    return list(dict.fromkeys(items))


def record_section(baseline: Baseline, print_: dict | None, rounds: list[dict], keys, probe: bool) -> dict:
    """`summary.record`: its rows and its own verdict. A probe does not vouch for anything."""
    incomparable = baseline.incomparable(print_)
    rows = [record_row(key, baseline, incomparable, rounds) for key in keys]
    reasons = _unique([part for r in rows if r["outcome"] == "incomplete" for part in r["reason"].split("; ")])
    result = verdict.gate_verdict([r for r in rows if r["outcome"] == "block"], _unique(incomparable + reasons))
    found = "probe-ok" if probe and result["verdict"] == "pass" else result["verdict"]
    return {"baseline_path": baseline.path, "baseline_sha256": baseline.sha256, "profile": print_,
            "baseline_profile": baseline.profile, "protocol": baseline.protocol, "entries": baseline.metrics,
            "rows": rows, "verdict": found, "reasons": result["reasons"]}


def memory_base_row(baseline: Baseline, print_: dict | None, rounds: list[dict]) -> dict:
    """Peak of series A of the candidate against peak of series A of the base,
    each round on its own: B has references, which the base does not measure."""
    entry = baseline.metrics.get("hwm_kb")
    noise = entry.get("noise") if isinstance(entry, dict) else None
    nu = noise_value(noise.get("base_A_noise")) if isinstance(noise, dict) else None
    row = {"metric": MEMORY_A_KEY, "kind": "memory_base", "base": {"state": None, "value": None},
           "candidate": {"state": None, "value": None}, "delta": None, "noise": nu, "limit": None,
           "outcome": "incomplete", "reason": None, "rounds": []}
    blocked = "; ".join(baseline.incomparable(print_))
    base_noise = noise.get("base_A_noise") if isinstance(noise, dict) else None
    outer_valid = noise_absent(noise) or noise_value(noise) is not None
    inner_valid = noise_absent(base_noise) or nu is not None
    if not blocked and (not baseline.cloud and nu is None or baseline.cloud and not (outer_valid and inner_valid)):
        blocked = f"record_no_noise:{MEMORY_A_KEY}"
    if blocked:
        row["reason"] = blocked
        return row
    # The bar is a margin, not a measured noise: `noise` stays null and nothing counts as improved.
    margin = verdict.GATE_BAR if nu is None else nu
    for round_ in rounds:
        b_state, b_value = peak([round_["base"]])
        c_state, c_value = peak([round_["candidate"]])
        cell = {"base": {"state": b_state, "value": b_value}, "candidate": {"state": c_state, "value": c_value},
                "delta": None, "limit": None, "outcome": side_outcome(b_state, c_state)}
        if cell["outcome"] is None:
            cell["delta"] = _delta(b_value, c_value)
            cell["limit"] = verdict.record_limit(b_value, margin)
            cell["outcome"] = verdict.record_outcome(c_value, b_value, margin)
        row["rounds"].append(cell)
    worst = _worst_cell(row["rounds"])
    row.update(base=worst["base"], candidate=worst["candidate"], delta=worst["delta"], limit=worst["limit"],
               outcome=worst["outcome"])
    if row["outcome"] == "incomplete":
        row["reason"] = f"memory_base_missing:{MEMORY_A_KEY}"
    return row


def second_base_judgement(section: dict, memory: dict | None) -> tuple[list[dict], list[str]]:
    """Rows and reasons the second base adds to the verdict of the whole gate;
    `record:` tells its block of a metric from the block of the old rule."""
    judged = [{"metric": f"record:{r['metric']}", "outcome": "block"} for r in section["rows"]
              if r["outcome"] == "block"]
    reasons = [r for r in section["reasons"] if not r.startswith("block: ")]
    if memory is not None and memory["outcome"] == "block":
        judged.append({"metric": "memory_base", "outcome": "block"})
    elif memory is not None and memory["outcome"] == "incomplete":
        reasons += memory["reason"].split("; ")
    return judged, _unique(reasons)


def _improved_metrics(section: dict) -> list[str]:
    return [r["metric"] for r in section["rows"] if any(c["improved"] for c in r["rounds"])]


def _names(round_: dict, aggregate: str) -> list[str]:
    return round_["names"]["B" if aggregate == "median_B" else "candidate"]


def _round_held(round_: dict) -> bool:
    return all(len(round_[part]) == RUNS and all(r["held"] for r in round_[part]) for part in ("base", "candidate", "B"))


def record_proposals(section: dict, baseline: Baseline, rounds: list[dict], answers: dict | None, label: str,
                     sha: str, print_: dict) -> list[dict]:
    """The metrics that beat their record by more than the noise in both full
    rounds, each at the worse of the two. `baseline.json` is moved by a commit
    of the person who reads these."""
    if len(rounds) != 2 or not all(_round_held(r) for r in rounds) or (answers or {}).get("outcome") != "ok":
        return []
    found = []
    for row in section["rows"]:
        if len(row["rounds"]) != 2 or not all(c["improved"] for c in row["rounds"]):
            continue
        values = [c["candidate"]["value"] for c in row["rounds"]]
        aggregate = row["aggregate"]
        found.append({
            "metric": row["metric"], "unit": row["unit"], "aggregate": aggregate, "value": max(values),
            "rounds": values, "previous_value": row["record"]["value"], "record_sha": sha,
            "measured_at": verdict.now_iso(), "noise": baseline.metrics[row["metric"]]["noise"], "profile": print_,
            "evidence": {"kind": "confirmed", "summary": f"data/gates/{label}/summary.json", "role": "candidate",
                         "series": {"median_A": "A", "median_B": "B", "max_A": "A"}[aggregate],
                         "runs": _names(rounds[0], aggregate), "confirmation": _names(rounds[1], aggregate)}})
    return found


# -- the gate ---------------------------------------------------------------------------


def _controls(args) -> dict:
    return {name: getattr(args, name) for name in ("control_burn_cpu_s", "control_start_delay_s",
                                                   "control_foreign_burn") if getattr(args, name, None)}


def cmd_gate(args, clock=None, builder=None, machine=None) -> int:
    clock = clock or RealClock()
    machine = machine or Machine()
    data = Data(args.data_dir)
    if not LABEL_RE.fullmatch(args.label or ""):
        raise HarnessError("label_invalid", f"{args.label}: letters, digits, `.`, `_`, `-`")
    budget = _budget(args)
    if not math.isfinite(budget) or budget < 0:
        raise HarnessError("budget_invalid", f"--busy-budget-min {budget}: a finite number of minutes, ≥ 0")
    os.makedirs(data.root, exist_ok=True)
    with open(data.path("gate.lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise HarnessError("gate_busy", "another gate holds this data dir") from None
        out_dir = data.path("gates", args.label)
        if os.path.exists(out_dir):
            raise HarnessError("gate_exists", f"gates/{args.label} exists; pass a new --label")
        os.makedirs(out_dir)
        summary = {"verdict": None, "reasons": [], "rows": [], "answers": None, "ceilings": [], "runs": [],
                   "noise": None, "controls": _controls(args) or None, "protocol": protocol(args),
                   "record": None, "memory_base": None, "record_proposals": [], "record_confirmation": None,
                   "base": {"label": args.base, "sha": None},
                   "candidate": {"label": args.candidate, "sha": None},
                   "started_at": verdict.now_iso(), "finished_at": None}
        try:
            _gate(args, clock, builder, machine, data, out_dir, summary)
        except (HarnessError, OSError, subprocess.CalledProcessError, ValueError) as exc:
            reason = exc.reason if isinstance(exc, HarnessError) else "harness_error"
            detail = exc.detail if isinstance(exc, HarnessError) else f"{type(exc).__name__}: {exc}"
            summary.update(verdict="incomplete", reasons=[f"{reason}: {detail}" if detail else reason])
        summary["finished_at"] = verdict.now_iso()
        write_json(os.path.join(out_dir, "summary.json"), summary)
        write_report(out_dir, summary)
        print(f"gate={summary['verdict']} reasons={'; '.join(summary['reasons']) or '-'} out={out_dir}")
        return {"pass": 0, "probe-ok": 0, "block": 1}.get(summary["verdict"], 2)


def protocol(args) -> dict:
    measured = {k: v for k, v in measured_protocol().items() if k not in ("temp", "build")}
    return {"gate_schema": GATE_SCHEMA, **measured, "ready_only": bool(getattr(args, "ready_only", False)),
            "bar": verdict.GATE_BAR, "foreign_cores_limit": verdict.GATE_FOREIGN_CORES,
            "hwm_limit_kb": verdict.GATE_HWM_LIMIT_KB, "refs_limits_s": verdict.GATE_REFS_LIMITS_S,
            "fast_path_limits_s": verdict.GATE_FAST_PATH_LIMITS_S,
            "busy_budget_min": _budget(args)}


def _budget(args) -> float:
    value = getattr(args, "busy_budget_min", None)
    return BUSY_BUDGET_MIN if value is None else value


def _gate(args, clock, builder, machine, data: Data, out_dir: str, summary: dict) -> None:
    ready_only = bool(args.ready_only)
    controls = _controls(args)
    probe = ready_only or bool(controls)
    keys = READY_ONLY_METRICS if ready_only else tuple(verdict.GATE_RECORD)
    baseline = Baseline(baseline_path(args))
    summary["record"] = record_section(baseline, None, [], keys, probe)
    source = check_source(data)
    print_ = fingerprint(machine, source)
    summary["record"] = record_section(baseline, print_, [], keys, probe)
    noise = None
    if not baseline.cloud:
        noise = read_noise(data)
        stale = noise_stale(noise, print_)
        summary["noise"] = {"status": stale or "current",
                            "values": {key: noise_of(noise, key) for key in METRICS} if noise else None}
        if stale is not None:
            summary.update(verdict="incomplete", reasons=[f"noise_stale: {stale}", *baseline.incomparable(print_)])
            return
    base, cand = build_pair(data, args.base, args.candidate, builder)
    summary["base"] = {"label": base["label"], "sha": base["sha"]}
    summary["candidate"] = {"label": cand["label"], "sha": cand["sha"]}
    if "control_burn_cpu_s" in controls:
        controls["burners"] = burn_count(controls["control_burn_cpu_s"], noise)
    spin = {k: v for k, v in controls.items() if k == "control_foreign_burn"}
    runner = Runner(clock, machine, source, print_, _budget(args), trace=args.trace_resources)
    runs = os.path.join(out_dir, "runs")
    reasons: list[str] = []
    rounds: list[dict] = []
    pairs: list = []

    def measure_round() -> None:
        found = new_round()
        rounds.append(found)

        def run(part: str, name: str, binary: dict, role: str, series: str, k: int, run_controls: dict) -> dict:
            found[part].append(runner.run(os.path.join(runs, name), binary, role, series, k, ready_only,
                                          run_controls))
            launch = runner.launches[-1]
            found["names"][part].append(launch["run"])
            return launch

        first = (len(rounds) - 1) * RUNS
        for k in range(1, RUNS + 1):
            b_launch = run("base", f"A-b{first + k}", base, "base", "A", k, spin)
            pairs.append((b_launch, run("candidate", f"A-c{first + k}", cand, "candidate", "A", k, controls)))
        if not ready_only:
            for k in range(1, RUNS + 1):
                run("B", f"B-c{first + k}", cand, "candidate", "B", k, controls)

    rows: list[dict] = []
    ceilings: list[dict] = []
    confirmation = {"requested": False, "triggers": [], "complete": False}
    try:
        measure_round()
        rows = rule_rows(rounds[0]["base"], rounds[0]["candidate"], noise, ready_only)
        wall = next(r for r in rows if r["metric"] in verdict.GATE_WALL)
        confirm_wall = wall["outcome"] == "confirm"
        improved = [] if probe else _improved_metrics(record_section(baseline, print_, rounds, keys, probe))
        if confirm_wall or improved:
            confirmation.update(requested=True, triggers=(["wall"] if confirm_wall else []) + improved)
            measure_round()
            confirmation["complete"] = all(_round_held(r) for r in rounds)
            if confirm_wall:
                confirm_row(wall, rounds[1]["base"], rounds[1]["candidate"])
    except MachineBusy:
        reasons.append("machine_busy")
        if not rows:
            rows = rule_rows(rounds[0]["base"], rounds[0]["candidate"], noise, ready_only)
    answers = None
    if not ready_only:
        ceilings = ceiling_rows(rounds[0]["candidate"], rounds[0]["B"],
                                (rounds[1]["candidate"], rounds[1]["B"]) if len(rounds) > 1 else None)
        answers = compare_answers(pairs)
        if answers["outcome"] == "block":
            reasons.append("answers_differ")
        elif answers["control"] is False:
            reasons.append("answers_control")
        elif answers["unconsulted"]:
            reasons.append("answers_unconsulted")
    section = record_section(baseline, print_, rounds, keys, probe)
    memory = None if ready_only else memory_base_row(baseline, print_, rounds)
    second_rows, second_reasons = second_base_judgement(section, memory)
    judged = rows + ceilings + ([{"metric": "answers", "outcome": answers["outcome"]}] if answers else []) + second_rows
    result = verdict.gate_verdict(judged, reasons + second_reasons)
    if probe and result["verdict"] == "pass":
        result["verdict"] = "probe-ok"
    proposals = [] if probe else record_proposals(section, baseline, rounds, answers, os.path.basename(out_dir),
                                                  cand["sha"], print_)
    summary.update(verdict=result["verdict"], reasons=result["reasons"], counts=result["counts"], rows=rows,
                   ceilings=ceilings, answers=answers, runs=runner.launches, busy_spent_s=runner.spent_s,
                   record=section, memory_base=memory, record_proposals=proposals, record_confirmation=confirmation)
    if getattr(args, "cloud_extras", False) and baseline.cloud and not probe:
        _gate_cloud_extras(args, clock, machine, data, out_dir, summary, cand)


# -- the night against the record -------------------------------------------------------


def _record_attempt_dir(data: Data, name: str) -> tuple[str, bool]:
    """(directory, it holds a finished measurement). A directory left without a
    summary is not a measurement; it stays, and the attempt gets a suffix."""
    attempt = 1
    while True:
        path = data.path("gates", name if attempt == 1 else f"{name}-{attempt}")
        if not os.path.exists(path):
            return path, False
        if os.path.isfile(os.path.join(path, "summary.json")):
            return path, True
        attempt += 1


def record_estimates(data: Data, date: str, print_: dict) -> dict:
    """Seconds per run of each series: the longest run of its held three on the
    latest earlier record night of this profile, or `RECORD_RUN_ESTIMATE_S`."""
    found = dict(RECORD_RUN_ESTIMATE_S)
    pending = set(found)
    for path in sorted(glob.glob(os.path.join(glob.escape(data.path("gates")), "record-night-*", "summary.json")),
                       reverse=True):
        summary = read_json(path)
        if summary.get("date", date) >= date or (summary.get("record") or {}).get("profile") != print_:
            continue
        for series in sorted(pending):
            durations = (summary.get("durations") or {}).get(series)
            if durations:
                found[series] = max(durations)
                pending.discard(series)
    return found


def _baseline_reference(path: str) -> dict:
    """The record file as an issue may name it: the repository's own path and
    commit; a path outside the repository is not published."""
    try:
        root = repo_root()
    except HarnessError:
        return {"path": os.path.basename(path), "commit": None}
    relative = os.path.relpath(os.path.abspath(path), root)
    return {"path": os.path.basename(path) if relative.startswith("..") else relative,
            "commit": git("rev-parse", "HEAD", cwd=root, check=False) or None}


def _record_result(summary_path: str | None, summary: dict | None, reasons: list[str], reused: bool = False) -> dict:
    return {"verdict": summary["verdict"] if summary else "incomplete",
            "record_verdict": (summary.get("record") or {}).get("verdict") if summary else None,
            "reasons": summary["reasons"] if summary else reasons, "summary": summary_path,
            "report": f"{os.path.dirname(summary_path)}/report.md" if summary_path else None, "reused": reused}


def _public_summary(out_dir: str) -> str:
    return f"data/gates/{os.path.basename(out_dir)}/summary.json"


def record_night(args, clock, data: Data, date: str, cand: dict, window, machine=None) -> dict:
    """Three runs of series A and three of series B of an already built develop
    against the numbers of the record: no base, no second round, no proposals.
    Whatever stands in the way is the reason of an incomplete record, and the
    warm set of the night goes on regardless."""
    machine = machine or Machine()
    os.makedirs(data.root, exist_ok=True)
    with open(data.path("gate.lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return _record_result(None, None, ["gate_busy"])
        try:
            out_dir, finished = _record_attempt_dir(data, f"record-night-{date}-{cand['sha'][:12]}")
            if finished:
                return _record_result(_public_summary(out_dir), read_json(os.path.join(out_dir, "summary.json")), [],
                                      reused=True)
            return _record_night(args, clock, data, date, cand, window, machine, out_dir)
        except (HarnessError, OSError, subprocess.CalledProcessError, ValueError) as exc:
            reason = exc.reason if isinstance(exc, HarnessError) else "harness_error"
            detail = exc.detail if isinstance(exc, HarnessError) else f"{type(exc).__name__}: {exc}"
            return _record_result(None, None, [f"{reason}: {detail}" if detail else reason])


def _record_night(args, clock, data: Data, date: str, cand: dict, window, machine, out_dir: str) -> dict:
    source = check_source(data, getattr(args, "corpora", None))
    print_ = fingerprint(machine, source)
    path = baseline_path(args)
    baseline = Baseline(path)
    estimates = record_estimates(data, date, print_)
    runner = Runner(clock, machine, source, print_, BUSY_BUDGET_MIN, lambda series: window.fits(estimates[series]))
    os.makedirs(out_dir)
    started_at = verdict.now_iso()
    found = new_round()
    reasons: list[str] = []
    try:
        for series, part in (("A", "candidate"), ("B", "B")):
            for k in range(1, RUNS + 1):
                found[part].append(runner.run(os.path.join(out_dir, "runs", f"{series}-c{k}"), cand, "candidate",
                                              series, k, False, {}))
                found["names"][part].append(runner.launches[-1]["run"])
    except MachineBusy:
        reasons.append("machine_busy")
    except WindowExhausted:
        reasons.append("window_exhausted")
    section = record_section(baseline, print_, [found], tuple(verdict.GATE_RECORD), False)
    ceilings = ceiling_rows(found["candidate"], found["B"])
    second_rows, second_reasons = second_base_judgement(section, None)
    result = verdict.gate_verdict(ceilings + second_rows, reasons + second_reasons)
    durations = {series: [r["duration_s"] for r in records]
                 for series, records in (("A", found["candidate"]), ("B", found["B"]))
                 if len(records) == RUNS and all(r["held"] for r in records)}
    values = [{"run": name, "series": series, "held": record["held"],
               "metrics": {key: record["metrics"].get(key) for key in verdict.GATE_RECORD}}
              for series, part in (("A", "candidate"), ("B", "B"))
              for name, record in zip(found["names"][part], found[part])]
    summary = {"mode": "record-night", "date": date, "candidate": {"label": cand["label"], "sha": cand["sha"]},
               # A night compares no release: its top verdict never says `pass`.
               "verdict": "ok" if result["verdict"] == "pass" else result["verdict"], "reasons": result["reasons"],
               "counts": result["counts"], "record": section, "ceilings": ceilings, "runs": runner.launches,
               "run_values": values, "durations": durations, "baseline": _baseline_reference(path),
               "artifacts": {"summary": _public_summary(out_dir),
                             "report": f"{os.path.dirname(_public_summary(out_dir))}/report.md"},
               "protocol": protocol(None), "controls": None, "noise": None, "busy_spent_s": runner.spent_s,
               "started_at": started_at, "finished_at": verdict.now_iso()}
    write_report(out_dir, summary)
    write_json(os.path.join(out_dir, "summary.json"), summary)
    return _record_result(_public_summary(out_dir), summary, [])


# -- cloud extras (doc3 and crm after the ERP gate) --------------------------------------

def _extra_protocol(corpus_id: str) -> dict:
    return dict(measured_protocol(), corpus=corpus_id, series="A", role="candidate", mode="full",
                variant="builtin")


def extra_baseline_path(corpus_id: str) -> str:
    return os.path.join(HERE, f"baseline-vkcloud-{corpus_id}.json")


def _finite(value) -> bool:
    return _finite_number(value)


def _safe_reason(value: str) -> str:
    return value.encode("utf-8", "backslashreplace").decode("utf-8")


def _clean_reasons(reasons: list[str]) -> list[str]:
    return _unique([_safe_reason(reason) for reason in reasons])


def _reason_code(exc: Exception, phase: str) -> str:
    if isinstance(exc, HarnessError):
        return exc.reason
    if isinstance(exc, MachineBusy):
        return "machine_busy"
    if isinstance(exc, WindowExhausted):
        return "window_exhausted"
    if isinstance(exc, OSError):
        return {"warm": "warm_failed", "measure": "measure_failed"}.get(phase, "prepare_failed")
    return {"warm": "warm_failed", "measure": "measure_failed"}.get(phase, "failed")


def _warm_snapshot(snap: str, meta: dict, clock, times: list[float]) -> None:
    """Read every tracked file of the ready snapshot twice; separately add the
    untracked working config of a source without a committed one. Each pass
    is recorded as soon as it finishes, so a failed second pass keeps the first."""
    untracked = (meta.get("config_origin") or {}).get("untracked") is True
    extra = os.fsencode(os.path.join(snap, corpus.CONFIG_NAME)) if untracked else None
    for _ in range(2):
        started = clock.now()
        listing = subprocess.run(["git", "ls-files", "-z"], cwd=snap, capture_output=True)
        if listing.returncode != 0:
            raise HarnessError("warm_failed", "git ls-files failed")
        paths = [os.path.join(os.fsencode(snap), name) for name in listing.stdout.split(b"\0") if name]
        if extra is not None:
            paths.append(extra)
        for path in paths:
            fd = None
            try:
                fd = os.open(path, os.O_RDONLY | getattr(os, "O_NONBLOCK", 0))
                if not stat.S_ISREG(os.fstat(fd).st_mode):
                    raise OSError("not a regular file")
                while True:
                    chunk = os.read(fd, 1 << 20)
                    if not chunk:
                        break
            except OSError:
                raise HarnessError("warm_failed", "a snapshot file cannot be read") from None
            finally:
                if fd is not None:
                    os.close(fd)
        times.append(round(clock.now() - started, 3))


def _extra_baseline_reasons(baseline: Baseline, print_: dict, protocol: dict) -> list[str]:
    reasons = list(baseline.reasons)
    for reason in baseline.incomparable(print_, protocol, strict=True):
        if reason not in reasons:
            reasons.append(reason)
    metrics = baseline.metrics if isinstance(baseline.metrics, dict) else {}
    if metrics:
        expected = set(EXTRA_KEYS)
        for key in sorted(expected - set(metrics)):
            reasons.append(f"baseline_invalid:{key}")
        for key in sorted(set(metrics) - expected):
            reasons.append(f"baseline_invalid:{key}")
        for key in EXTRA_KEYS:
            if key not in metrics:
                continue
            invalid = baseline.invalid(key)
            if invalid:
                reasons.append(invalid)
            elif not noise_absent((metrics[key] or {}).get("noise")
                                  if isinstance(metrics[key], dict) else None):
                reasons.append(f"baseline_invalid:{key}")
    return _clean_reasons(reasons)


def _extra_metric_value(key: str, value):
    if not _finite(value):
        return None
    if key == "hwm_kb" and value <= 0:
        return None
    return value


def _extra_aggregate(records: list[dict], key: str):
    if len(records) != RUNS or not all(record.get("held") for record in records):
        return None, None, None
    values = []
    for record in records:
        value = _extra_metric_value(key, (record.get("metrics") or {}).get(key))
        if value is None:
            return None, None, None
        values.append(float(value))
    round_ = new_round()
    round_["candidate"] = records
    state, value = _round_side(key, round_)
    if state != "valid" or not _finite(value):
        return None, None, None
    return value, min(values), max(values)


def _extra_metrics(record: dict) -> dict:
    metrics = record.get("metrics") or {}
    return {key: _extra_metric_value(key, metrics.get(key)) for key in EXTRA_KEYS}


def _public_extra_runs(corpus_id: str, launches: list[dict]) -> list[dict]:
    rows = []
    for launch in launches:
        item = {key: value for key, value in launch.items() if key != "dir"}
        item["run"] = f"{corpus_id}/{launch['run']}"
        rows.append(item)
    return rows


def _extra_run_values(corpus_id: str, returned: list[tuple[dict, str]]) -> list[dict]:
    values = []
    for record, name in returned:
        values.append({
            "run": f"{corpus_id}/{name}",
            "k": record.get("k"),
            "held": bool(record.get("held")),
            "series": record.get("series"),
            "candidate_sha": (record.get("binary") or {}).get("sha"),
            "duration_s": record.get("duration_s"),
            "metrics": _extra_metrics(record),
        })
    return values


def _empty_extra(corpus_id: str) -> dict:
    return {"verdict": "incomplete", "reasons": [], "profile": None,
            "protocol": _extra_protocol(corpus_id), "config_origin": None, "baseline_sha256": None,
            "warm_s": [], "duration_s": 0.0, "busy_spent_s": 0.0, "runs": [], "run_values": [], "rows": []}


def _extra_comparison_issues(baseline: Baseline, aggregates: dict) -> list[str]:
    issues = []
    for key in EXTRA_KEYS:
        c = aggregates.get(key, (None, None, None))[0]
        if c is None:
            continue
        entry = baseline.metrics.get(key)
        if not isinstance(entry, dict):
            continue
        r_value = entry.get("value")
        if not _finite_number(r_value) or r_value <= 0:
            continue
        try:
            delta = (c - r_value) / r_value
            limit = verdict.record_limit(r_value, verdict.GATE_BAR) if key != "graph_ready_cpu_s" else None
        except (OverflowError, ZeroDivisionError):
            issues.append(f"baseline_invalid:{key}")
            continue
        if not _finite_number(delta) or (limit is not None and not _finite_number(limit)):
            issues.append(f"baseline_invalid:{key}")
    return _unique(issues)


def _extra_rows(baseline: Baseline | None, mode: str, aggregates: dict) -> list[dict]:
    rows = []
    for key in EXTRA_KEYS:
        c, smallest, largest = aggregates.get(key, (None, None, None))
        row = {"metric": key, "unit": verdict.GATE_RECORD[key][0], "aggregate": verdict.GATE_RECORD[key][1],
               "C": c, "min": smallest, "max": largest, "R": None, "delta": None, "limit": None,
               "outcome": "observation" if key == "graph_ready_cpu_s" else "incomplete"}
        if key != "graph_ready_cpu_s" and mode == "initial":
            row["outcome"] = "initial"
        if mode == "compare" and baseline is not None:
            r_value = (baseline.metrics.get(key) or {}).get("value")
            if _finite(r_value) and r_value > 0:
                row["R"] = r_value
                if c is not None:
                    try:
                        delta = (c - r_value) / r_value
                        limit = verdict.record_limit(r_value, verdict.GATE_BAR) \
                            if key != "graph_ready_cpu_s" else None
                    except (OverflowError, ZeroDivisionError):
                        delta, limit = None, None
                    if _finite(delta) and (limit is None or _finite(limit)):
                        row["delta"] = delta
                        if limit is not None:
                            row["limit"] = limit
                            outcome = verdict.record_outcome(c, r_value, verdict.GATE_BAR)
                            row["outcome"] = "warning" if outcome == "block" else "ok"
        rows.append(row)
    return rows


def _extra_corpus(corpus_id: str, args, clock, machine, data: Data, cand: dict, manifest: dict,
                  spent_before_s: float, out_dir: str) -> tuple[dict, float]:
    extra = _empty_extra(corpus_id)
    started = clock.now()
    returned: list[tuple[dict, str]] = []
    issues: list[str] = []
    runner = None
    profile = None
    baseline = None
    baseline_error = None
    phase = "prepare"
    try:
        entry = manifest["corpora"].get(corpus_id)
        if entry is None or entry.get("mode") != "full" or \
                (corpus_id == "doc3" and not entry.get("config")) or \
                (corpus_id == "crm" and bool(entry.get("config"))):
            raise HarnessError("manifest_invalid", "cloud extras corpus entry")
        try:
            baseline = Baseline(extra_baseline_path(corpus_id))
            extra["baseline_sha256"] = baseline.sha256
        except Exception:
            baseline = None
            baseline_error = "baseline_invalid:metrics"
        meta = corpus.make_snapshot(data, manifest, corpus_id)
        snap = data.snapshot(corpus_id)
        corpus.prepare_snapshot(snap, meta, "builtin")
        source = {"id": corpus_id, "root": snap, "commit": meta["commit"],
                  "config_sha256": meta["variants"]["builtin"]["config_sha256"],
                  "snapshot_meta": meta}
        profile = fingerprint(machine, source)
        extra["profile"] = profile
        origin = meta.get("config_origin") or {}
        extra["config_origin"] = {key: origin[key] for key in ("override", "untracked", "sha256")
                                  if key in origin}
        phase = "warm"
        _warm_snapshot(snap, meta, clock, extra["warm_s"])
        phase = "measure"
        budget_min = max(0.0, _budget(args) - spent_before_s / 60.0)
        remaining_s = max(0.0, _budget(args) * 60.0 - spent_before_s)
        runner = Runner(clock, machine, source, profile, budget_min, trace=args.trace_resources,
                        budget_s=remaining_s)
        for k in range(1, RUNS + 1):
            record = runner.run(os.path.join(out_dir, "runs", corpus_id, f"A-c{k}"), cand, "candidate",
                                "A", k, False, {})
            returned.append((record, runner.launches[-1]["run"]))
    except Exception as exc:  # one corpus is incomplete; its neighbour is measured independently
        issues.append(_reason_code(exc, phase))
    finally:
        if runner is not None:
            extra["runs"] = _public_extra_runs(corpus_id, runner.launches)
            extra["busy_spent_s"] = runner.spent_s
        extra["run_values"] = _extra_run_values(corpus_id, returned)
    aggregates: dict = {}
    try:
        records = [record for record, _ in returned]
        series_issues = list(issues)
        if len(returned) != RUNS and not issues:
            series_issues.append("runs_incomplete")
        if len(returned) == RUNS and not all(record.get("held") for record in records):
            failed = [record.get("reason") or "run_failed" for record in records if not record.get("held")]
            series_issues.extend(failed)
        aggregates = {key: _extra_aggregate(records, key) for key in EXTRA_KEYS}
        if len(returned) == RUNS and all(record.get("held") for record in records):
            for key in EXTRA_DECISIVE:
                if aggregates[key][0] is None:
                    series_issues.append(f"missing_decisive:{key}")
        series_issues = _unique(series_issues)
        baseline_absent = baseline is not None and baseline.absent
        if baseline is None:
            baseline_issues = [baseline_error] if baseline_error else ([] if series_issues else ["baseline_missing"])
        elif baseline_absent:
            baseline_issues = []
        elif profile is None:
            baseline_issues = list(baseline.reasons)
        else:
            try:
                baseline_issues = _extra_baseline_reasons(baseline, profile, extra["protocol"])
            except Exception:
                baseline_issues = ["baseline_invalid:metrics"]
        if baseline is not None and not baseline_absent and not baseline_issues and profile is not None:
            baseline_issues = _extra_comparison_issues(baseline, aggregates)
        issues_all = _unique(series_issues + baseline_issues)
        if issues_all:
            mode = "incomplete"
        elif baseline_absent:
            mode = "initial"
        else:
            mode = "compare"
        extra["rows"] = _extra_rows(baseline, mode, aggregates)
        if mode == "incomplete":
            extra["verdict"] = "incomplete"
            extra["reasons"] = _clean_reasons(issues_all)
        elif mode == "initial":
            extra["verdict"] = "initial"
            extra["reasons"] = []
        else:
            warnings = [row["metric"] for row in extra["rows"]
                        if row["metric"] != "graph_ready_cpu_s" and row["outcome"] == "warning"]
            extra["verdict"] = "warning" if warnings else "ok"
            extra["reasons"] = []
    except Exception as exc:  # never let one corpus escape into the ERP result
        code = _reason_code(exc, "aggregate")
        extra["rows"] = _extra_rows(None, "incomplete", aggregates)
        extra["verdict"] = "incomplete"
        extra["reasons"] = _clean_reasons([code])
    extra["duration_s"] = clock.now() - started
    return extra, extra["busy_spent_s"]


def _gate_cloud_extras(args, clock, machine, data: Data, out_dir: str, summary: dict, cand: dict) -> None:
    erp_verdict = summary["verdict"]
    summary["erp_verdict"] = erp_verdict
    extras = {}
    manifest = None
    manifest_reason = None
    try:
        manifest = corpus.load_manifest(data.path("corpora.toml"))
    except Exception as exc:
        manifest_reason = exc.reason if isinstance(exc, HarnessError) else "manifest_invalid"
    spent = float(summary.get("busy_spent_s") or 0.0)
    for corpus_id in EXTRA_CORPORA:
        if manifest is None:
            extra = _empty_extra(corpus_id)
            extra["verdict"] = "incomplete"
            extra["reasons"] = [manifest_reason or "manifest_invalid"]
            extra["rows"] = _extra_rows(None, "incomplete", {})
        else:
            try:
                extra, spent_here = _extra_corpus(corpus_id, args, clock, machine, data, cand, manifest,
                                                  spent, out_dir)
            except Exception as exc:
                extra = _empty_extra(corpus_id)
                extra["reasons"] = [_reason_code(exc, "prepare")]
                extra["rows"] = _extra_rows(None, "incomplete", {})
                spent_here = 0.0
            spent += spent_here
        extras[corpus_id] = extra
    summary["extra_corpora"] = extras
    incomplete = [(corpus_id, extra) for corpus_id, extra in extras.items()
                  if extra.get("verdict") == "incomplete"]
    if erp_verdict == "block":
        verdict_name = "block"
    elif erp_verdict == "incomplete" or incomplete:
        verdict_name = "incomplete"
    else:
        verdict_name = "pass"
    summary["verdict"] = verdict_name
    if incomplete:
        reasons = summary.setdefault("reasons", [])
        for corpus_id, extra in incomplete:
            for reason in extra.get("reasons") or []:
                item = f"{corpus_id}: {reason}"
                if item not in reasons:
                    reasons.append(item)


# -- report ---------------------------------------------------------------------------


GROWTH_BASIS = {
    "growth_traded": "рост {what} принят как размен на ускорение (сокращение стены не меньше роста {what})",
    "growth_not_repaid": "блок: рост {what} больше 5 % не окуплен сокращением стены",
}
# The record has a limit of its own for each metric: no bar is named here.
RECORD_GROWTH_BASIS = {
    "growth_traded": "рост {what} выше предела рекорда {limit} принят как размен на ускорение "
                     "(сокращение стены против рекорда не меньше роста {what})",
    "growth_not_repaid": "блок: рост {what} выше предела рекорда {limit} не окуплен сокращением стены против рекорда",
}
LIMIT_BASIS = {"noise": "шум записи (ν)", "bar_no_noise": "бар 5 %, шум отсутствует"}
OBSERVATION_TEXT = "наблюдение; на вердикт не влияет"


def _pct(value) -> str:
    return "-" if value is None else f"{value * 100:+.1f}%"


def _share(value) -> str:
    return "-" if value is None else f"{value * 100:.2f}%"


def _side_text(side: dict) -> str:
    return verdict.fmt(side["value"]) if side["state"] == "valid" else side["state"]


def _aggregate_text(aggregate: dict) -> str:
    return f"{aggregate['count']}/{aggregate['files_affected']}/{aggregate['severity']}"


def _outcome_text(outcome: str) -> str:
    return OBSERVATION_TEXT if outcome == "observation" else outcome


def _source_text(source: dict) -> str:
    return f"{source['provider']} {source['state']}" if source.get("provider") else str(source.get("state"))


def _unconsulted_text(gap: dict) -> str:
    """`<answer> (<side>: <provider> <state>)` for the pair line."""
    sides = [f"{name}: {', '.join(map(_source_text, gap[side]))}"
             for side, name in (("base", "база"), ("candidate", "кандидат")) if gap.get(side)]
    return f"{gap['answer']} ({'; '.join(sides)})"


def _pair_line(pair: dict) -> str:
    """A pair of the answers section: the answers that differ, and separately
    those that were not compared because a source did not answer."""
    differ = ", ".join(pair["differ"])
    gaps = pair.get("unconsulted") or []
    if gaps:
        named = f"не сравнено: {', '.join(map(_unconsulted_text, gaps))}"
        return f"- {pair['pair']}: {differ}; {named}" if differ else f"- {pair['pair']}: {named}"
    return f"- {pair['pair']}: {differ or 'равны'}"


def _record_lines(summary: dict) -> list[str]:
    """The sections of the second base; a summary older than it has none, which
    says nothing about passing it."""
    record = summary.get("record")
    night = summary.get("mode") == "record-night"
    lines = ["## Рекорд", ""]
    if record is None:
        lines += ["- ратчет не измерялся", ""]
    else:
        lines += [f"- итог: **{record['verdict']}**", f"- причины: {'; '.join(record['reasons']) or '-'}",
                  f"- baseline: {record['baseline_path']} (sha256 {record['baseline_sha256'] or '-'})", "",
                  "| метрика | агрегат | рекорд | кандидат | Δ | ν | предел | основание предела | SHA рекорда | "
                  "источник | исход | причина |",
                  "|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for row in record["rows"]:
            evidence = row["record"]["evidence"]
            candidate = row["candidate"]
            shown = verdict.fmt(candidate["value"]) if candidate["state"] == "valid" else candidate["state"] or "-"
            lines.append(f"| {row['metric']} | {row['aggregate']} | {verdict.fmt(row['record']['value'])} | {shown} | "
                         f"{_pct(row['delta'])} | {_share(row['noise'])} | {verdict.fmt(row['limit'])} | "
                         f"{LIMIT_BASIS.get(row.get('limit_basis'), '-')} | "
                         f"{str(row['record']['sha'] or '-')[:12]} | "
                         f"{evidence.get('kind', '-') if isinstance(evidence, dict) else '-'} | "
                         f"{_outcome_text(row['outcome'])} | {row['reason'] or '-'} |")
        lines.append("")
        for row in record["rows"]:
            basis = RECORD_GROWTH_BASIS.get(row.get("basis"))
            if basis:
                what = row["metric"]
                lines += [f"- {what}: {basis.format(what=what, limit=verdict.fmt(row['limit']))}; "
                          f"Δ стены {_pct(row.get('wall_delta'))}, Δ {what} {_pct(row['delta'])}.", ""]
    if night:
        return lines
    lines += ["## Память A/A", ""]
    memory = summary.get("memory_base")
    if memory is None:
        lines += ["- не измерялась", ""]
    else:
        lines += [f"- пик A базы: {_side_text(memory['base']) if memory['base']['state'] else '-'}; "
                  f"пик A кандидата: {_side_text(memory['candidate']) if memory['candidate']['state'] else '-'}; "
                  f"Δ {_pct(memory['delta'])}; ν {_share(memory['noise'])}; предел {verdict.fmt(memory['limit'])}; "
                  f"исход {memory['outcome']}" + (f" ({memory['reason']})" if memory["reason"] else ""), ""]
    lines += ["## Предложения рекорда", ""]
    if record is None:
        lines += ["- ратчет не измерялся", ""]
        return lines
    confirmation = summary.get("record_confirmation") or {}
    if confirmation.get("requested"):
        lines += [f"- второй раунд: {', '.join(confirmation['triggers'])}; "
                  f"{'полный' if confirmation['complete'] else 'неполный'}"]
    proposals = summary.get("record_proposals") or []
    answers = (summary.get("answers") or {}).get("outcome")
    lines += [f"- {p['metric']}: {verdict.fmt(p['previous_value'])} → {verdict.fmt(p['value'])} {p['unit']}, "
              f"раунды {', '.join(verdict.fmt(v) for v in p['rounds'])}, SHA {p['record_sha']}" for p in proposals] or \
        [f"- нет (критерий ответов: {answers})" if answers and answers != "ok" else "- нет"]
    return lines + [""]


def _load_cell(run: dict) -> str:
    if "load_contaminated" not in run and "load_windows" not in run:
        return "контроль только до готовности"
    value = run.get("load_contaminated")
    if value is None:
        return "missing"
    return str(bool(value)).lower()


def _window_num(value) -> str:
    if value is None:
        return "missing"
    return verdict.fmt(value)


def _window_rows(runs: list[dict]) -> list[str]:
    rows = []
    for run in runs:
        if "load_windows" not in run:
            rows.append(f"| {run['run']} | - | - | - | контроль только до готовности | - | - |")
            continue
        for window in run.get("load_windows") or []:
            start, end = window.get("start_s"), window.get("end_s")
            span = "missing" if start is None and end is None else f"{_window_num(start)}–{_window_num(end)}"
            judged = window.get("foreign_cores_mean") is not None or window.get("foreign_cores_max") is not None \
                or window.get("contaminated")
            flag = str(bool(window.get("contaminated"))).lower() if judged else "missing"
            rows.append(f"| {run['run']} | {window.get('name', '-')} | {span} | "
                        f"{window.get('samples', 'missing')} | {_window_num(window.get('foreign_cores_mean'))} | "
                        f"{_window_num(window.get('foreign_cores_max'))} | {flag} |")
    return rows


def write_report(out_dir: str, summary: dict) -> None:
    lines = [f"# Гейт {os.path.basename(out_dir)}", "",
             f"- вердикт: **{summary['verdict']}**",
             f"- причины: {'; '.join(summary['reasons']) or '-'}"]
    if summary.get("mode") == "record-night":
        lines.append("- режим: ночная проверка рекорда, не гейт релиза")
    else:
        lines.append(f"- база: {summary['base']['label']} {summary['base']['sha'] or '-'}")
    lines += [f"- кандидат: {summary['candidate']['label']} {summary['candidate']['sha'] or '-'}",
              f"- калибровка: {(summary.get('noise') or {}).get('status', '-')}",
              f"- контроли: {json.dumps(summary['controls'], ensure_ascii=False) if summary['controls'] else '-'}",
              ""]
    rows = summary.get("rows") or []
    if summary.get("mode") != "record-night":
        lines += ["## Прошлый релиз", ""]
    if rows:
        lines += ["| метрика | род | база | кандидат | Δ | ν | предел | Δ′ | исход |",
                  "|---|---|---|---|---|---|---|---|---|"]
        for row in rows:
            noise = "-" if row["noise"] is None else f"{row['noise'] * 100:.1f}%"
            confirm = _pct((row.get("confirm") or {}).get("delta"))
            limit = "-" if row["limit"] is None else f"{row['limit'] * 100:.1f}%"
            missing = f" ({row['reason']})" if row.get("reason") else ""
            lines.append(f"| {row['metric']} | {row['kind']} | {_side_text(row['base'])} | "
                         f"{_side_text(row['candidate'])} | {_pct(row['delta'])} | {noise} | "
                         f"{limit} | {confirm} | {_outcome_text(row['outcome'])}{missing} |")
        wall = next((r for r in rows if r["kind"] == "wall"), None)
        if wall is not None and wall["noise"] is not None:
            lines += ["", f"Стеночная метрика решает от Δ > max(5 %, ν) = {wall['limit'] * 100:.1f} % "
                          f"(ν = {wall['noise'] * 100:.1f} %); меньший сдвиг стены от шума не отличим.", ""]
        for row in rows:
            basis = GROWTH_BASIS.get(row.get("basis"))
            if basis:
                what = row["metric"]
                lines += [f"- {row['metric']}: {basis.format(what=what)}; Δ стены {_pct(row.get('wall_delta'))}, "
                          f"Δ {what} {_pct(row['delta'])}.", ""]
    elif summary.get("mode") != "record-night":
        lines += ["- не измерялся", ""]
    lines += _record_lines(summary)
    ceilings = summary.get("ceilings") or []
    if ceilings:
        lines += ["## Потолки", "", "| метрика | кандидат | предел | исход |", "|---|---|---|---|"]
        lines += [f"| {r['metric']} | {_side_text(r['candidate'])} | {verdict.fmt(r['limit'])} | {r['outcome']} |"
                  for r in ceilings]
        lines.append("")
    answers = summary.get("answers")
    if answers:
        lines += ["## Ответы", "", f"- исход: {answers['outcome']}; контроль: {answers['control']}"]
        lines += [_pair_line(p) for p in answers["pairs"]]
        lines += ["", "Ответ, у которого источник не опрошен (`not_ready`/`failed`), не сравнивается: прогон "
                      "остаётся засчитанным, метрики действительны, критерий ответов неполон "
                      "(`answers_unconsulted`), гейт повторяют с новой меткой. Состояния `not_asked` и "
                      "`unavailable` пробелом не считаются.", ""]
        lines += ["Агрегаты свипа вердикт не меняют: корректность диагностик судят тесты проекта и "
                      "CHANGELOG «Изменения поведения», гейт судит время и память. Изменения функционала "
                      "не расширяют временные пределы.", ""]
        for title, key, head, cells in (
                ("Новые коды", "new_codes", "| код | count | files_affected |",
                 lambda i: f"| {i['code']} | {i['count']} | {i['files_affected']} |"),
                ("Исчезнувшие коды", "vanished_codes", "| код | count | files_affected |",
                 lambda i: f"| {i['code']} | {i['count']} | {i['files_affected']} |"),
                ("Изменённые коды", "changed_codes", "| код | было (count/files_affected/severity) | стало |",
                 lambda i: f"| {i['code']} | {_aggregate_text(i['base'])} | {_aggregate_text(i['candidate'])} |")):
            lines += [f"## {title}", ""]
            items = answers.get(key) or []
            if items:
                lines += [head, "|---|---|---|", *map(cells, items)]
            else:
                lines.append("-")
            lines.append("")
    runs = summary.get("runs") or []
    if runs:
        lines += ["## Прогоны", "", "| прогон | сторона | серия | засчитан | причина | foreign_cores | загрязнено |",
                  "|---|---|---|---|---|---|---|"]
        lines += [f"| {r['run']} | {r['role']} | {r['series']} | {str(r['held']).lower()} | {r['reason'] or '-'} | "
                  f"{verdict.fmt(r['foreign_cores'])} | {_load_cell(r)} |" for r in runs]
        lines += ["", "| прогон | окно | начало–конец, с | интервалы | среднее, ядра | максимум, ядра | загрязнено |",
                  "|---|---|---|---|---|---|---|"]
        lines += _window_rows(runs)
        lines.append("")
    if "extra_corpora" in summary:
        lines += _extra_report_lines(summary)
    with open(os.path.join(out_dir, "report.md"), "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines) + "\n")


def _extra_report_lines(summary: dict) -> list[str]:
    lines = ["## Облачное дополнение: doc3 и crm", "",
             f"- итог ЕРП: **{summary.get('erp_verdict', '-')}**",
             f"- итог с дополнением: **{summary.get('verdict', '-')}**", ""]
    for corpus_id in EXTRA_CORPORA:
        extra = (summary.get("extra_corpora") or {}).get(corpus_id)
        if extra is None:
            continue
        lines += [f"### {corpus_id}", "",
                  f"- исход: **{extra.get('verdict')}**",
                  f"- причины: {'; '.join(extra.get('reasons') or []) or '-'}",
                  "- время прогрева: " + (", ".join(verdict.fmt(value) for value in extra.get("warm_s") or [])
                                           or "-") + " с",
                  f"- длительность: {verdict.fmt(extra.get('duration_s'))} с",
                  f"- ожидание и повторы: {verdict.fmt(extra.get('busy_spent_s'))} с",
                  f"- хеш ряда: {extra.get('baseline_sha256') or '-'}"]
        origin = extra.get("config_origin")
        if origin:
            flags = ["override" if origin.get("override") else "tracked",
                     "untracked" if origin.get("untracked") else "in-tree"]
            lines.append(f"- происхождение конфига: {', '.join(flags)}; sha256 {origin.get('sha256') or '-'}")
        lines.append("")
        runs = extra.get("runs") or []
        if runs:
            lines += ["| прогон | k | роль | серия | засчитан | причина | foreign_cores | загрязнено |",
                      "|---|---|---|---|---|---|---|---|"]
            for run in runs:
                lines.append(f"| {run.get('run')} | {run.get('k')} | {run.get('role')} | {run.get('series')} | "
                             f"{str(bool(run.get('held'))).lower()} | {run.get('reason') or '-'} | "
                             f"{verdict.fmt(run.get('foreign_cores'))} | "
                             f"{str(bool(run.get('load_contaminated'))).lower()} |")
            lines.append("")
        values = extra.get("run_values") or []
        if values:
            lines += ["| прогон | k | засчитан | серия | SHA кандидата | длительность, с | " +
                      " | ".join(EXTRA_KEYS) + " |",
                      "|" + "---|" * (6 + len(EXTRA_KEYS))]
            for item in values:
                metrics = item.get("metrics") or {}
                cells = [verdict.fmt(metrics.get(key)) for key in EXTRA_KEYS]
                lines.append(f"| {item.get('run')} | {item.get('k')} | {str(bool(item.get('held'))).lower()} | "
                             f"{item.get('series')} | {item.get('candidate_sha') or '-'} | "
                             f"{verdict.fmt(item.get('duration_s'))} | " + " | ".join(cells) + " |")
            lines.append("")
        rows = extra.get("rows") or []
        if rows:
            lines += ["| метрика | единица | агрегат | C | min | max | R | Δ | предел | исход |",
                      "|---|---|---|---|---|---|---|---|---|---|"]
            for row in rows:
                lines.append(f"| {row.get('metric')} | {row.get('unit')} | {row.get('aggregate')} | "
                             f"{verdict.fmt(row.get('C'))} | {verdict.fmt(row.get('min'))} | "
                             f"{verdict.fmt(row.get('max'))} | {verdict.fmt(row.get('R'))} | "
                             f"{_pct(row.get('delta'))} | {verdict.fmt(row.get('limit'))} | "
                             f"{row.get('outcome')} |")
            lines.append("")
    return lines


# -- calibration ------------------------------------------------------------------------


def cmd_gate_calibrate(args, clock=None, builder=None, machine=None) -> int:
    clock = clock or RealClock()
    machine = machine or Machine()
    data = Data(args.data_dir)
    count = verdict.NOISE_SERIES if args.series is None else args.series
    if count < verdict.NOISE_SERIES:
        # Fewer series medians make the spread a poor, down to zero, estimate of noise.
        raise HarnessError("series_invalid", f"--series {count}: the noise needs {verdict.NOISE_SERIES} series")
    if args.record_metrics_only and args.base != RECORD_CALIBRATION_BASE:
        raise HarnessError("base_invalid", f"--record-metrics-only measures {RECORD_CALIBRATION_BASE}, not {args.base}")
    os.makedirs(data.root, exist_ok=True)
    with open(data.path("gate.lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise HarnessError("gate_busy", "another gate holds this data dir") from None
        source = check_source(data)
        print_ = fingerprint(machine, source)
        base, _ = build_pair(data, args.base, None, builder)
        root = data.path("gate-cal", f"{base['label']}-{base['sha'][:12]}")
        if args.record_metrics_only:
            return _calibrate_record(clock, machine, data, source, print_, base, root, count)
        groups, busy = [], []
        for index in range(1, count + 1):
            series_dir = os.path.join(root, f"s{index}")
            shutil.rmtree(series_dir, ignore_errors=True)
            runner = Runner(clock, machine, source, print_, BUSY_BUDGET_MIN)
            records = []
            try:
                for k in range(1, RUNS + 1):
                    records.append(runner.run(os.path.join(series_dir, f"r{k}"), base, "base", "A", k, False, {},
                                              record_path=os.path.join(series_dir, f"r{k}.json")))
            except MachineBusy:
                busy.append(index)
            groups.append({(CORPUS, SCENARIO, TEMP): records})
        entries = verdict.build_noise(groups, lambda sdir: verdict.GATE_METRICS)
        values = {key.rsplit("/", 1)[1]: entry["noise"] for key, entry in entries.items()}
        # An observed metric without a noise is told in its row; it keeps no calibration from the gate.
        written = bool(values) and all(v is not None for k, v in values.items() if k not in verdict.GATE_OBSERVED)
        if written:
            write_json(data.path("gate-noise.json"), {
                "schema": verdict.NOISE_SCHEMA, "harness_schema": HARNESS_SCHEMA, "gate_schema": GATE_SCHEMA,
                "fingerprints": {CORPUS: print_},
                "binary": {"label": base["label"], "sha": base["sha"], "sha256": base["sha256"]},
                "created_at": verdict.now_iso(), "entries": entries})
        print(f"gate-calibrate binary={base['label']} series={count} "
              f"busy={','.join(f's{i}' for i in busy) or '-'} written={str(written).lower()} " +
              " ".join(f"nu.{key}={verdict.fmt(value)}" for key, value in sorted(values.items())))
        return 0 if written else 2


def record_noise_entries(groups: list[tuple[list, list]], binary: dict, print_: dict) -> dict:
    """{noise key: entry} of the aggregates a record judges that the old
    calibration does not hold, over series of (A, B). Every entry names its own
    binary, profile and date: they are not those of the root of `gate-noise.json`.
    A number needs every series with both of its threes: a failed run never
    turns into a zero spread."""
    def aggregates(key: str, series_a: list, series_b: list) -> tuple[str, float | None]:
        if key == MEMORY_A_KEY:
            return peak([series_a])
        return peak([series_a, series_b]) if key == "hwm_kb" else side(series_b, verdict.Metric(key, key))

    identity = {"binary": {"label": binary["label"], "sha": binary["sha"], "sha256": binary["sha256"]},
                "fingerprint": print_, "created_at": verdict.now_iso()}
    keys = (MEMORY_A_KEY, "hwm_kb", *REFS_METRICS)
    found = {key: [aggregates(key, a, b) for a, b in groups] for key in keys}
    full = all(state == "valid" for sides in found.values() for state, _ in sides)
    entries = {}
    for key, sides in found.items():
        values = [value for state, value in sides if state == "valid"]
        entry = {**identity, "aggregates": values, "states": [state for state, _ in sides],
                 "noise": verdict.spread_noise(values) if full else None}
        if entry["noise"] is None:
            entry["reason"] = ("zero median" if full else "not valid in every series" if len(values) < len(sides)
                               else "another aggregate is not valid in every series")
        entries[verdict.noise_key(CORPUS, SCENARIO, TEMP, key)] = entry
    return entries


def _calibrate_record(clock, machine, data: Data, source: dict, print_: dict, base: dict, root: str,
                      count: int) -> int:
    """`gate-calibrate --record-metrics-only`: its own series of A×3+B×3 of a
    fixed binary. The numbers join `gate-noise.json` only when the profile is
    the one of its calibration; its entries are never remeasured or replaced."""
    groups, busy = [], []
    for index in range(1, count + 1):
        series_dir = os.path.join(root, f"record-s{index}")
        shutil.rmtree(series_dir, ignore_errors=True)
        runner = Runner(clock, machine, source, print_, BUSY_BUDGET_MIN)
        series_a, series_b = [], []
        try:
            for name, series, records in (("A-b", "A", series_a), ("B-b", "B", series_b)):
                for k in range(1, RUNS + 1):
                    records.append(runner.run(os.path.join(series_dir, f"{name}{k}"), base, "base", series, k, False, {}))
        except MachineBusy:
            busy.append(index)
        groups.append((series_a, series_b))
    entries = record_noise_entries(groups, base, print_)
    values = {key.rsplit("/", 1)[1]: entry["noise"] for key, entry in entries.items()}
    measured = all(value is not None for value in values.values())
    noise = read_noise(data)
    calibrated = ((noise or {}).get("fingerprints") or {}).get(CORPUS)
    differs = ["gate-noise.json"] if calibrated is None else _differing(calibrated, print_)
    write_json(os.path.join(root, "record-noise.json"),
               {"schema": verdict.NOISE_SCHEMA, "gate_schema": GATE_SCHEMA, "differs_from_calibration": differs,
                "entries": entries})
    merged = measured and not differs
    if merged:
        write_json(data.path("gate-noise.json"), {**noise, "entries": {**noise["entries"], **entries}})
    print(f"gate-calibrate record-metrics binary={base['label']} series={count} "
          f"busy={','.join(f's{i}' for i in busy) or '-'} merged={str(merged).lower()} "
          f"differs={','.join(differs) or '-'} " +
          " ".join(f"nu.{key}={verdict.fmt(value)}" for key, value in sorted(values.items())))
    return 0 if merged else 2
