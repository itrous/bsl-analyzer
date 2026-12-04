"""Process accounting for one measured run (plan §6.4).

Every process the harness starts carries `PERF_NIGHTLY_RUN=<run id>` in its
environment, and children (the LSP relay's daemon, the MCP proxy's daemon)
inherit it. The run's tracked set is every process of this user whose
`/proc/<pid>/environ` holds that exact pair; RSS and CPU are sums over it, and
stopping a run signals exactly that set by PID — never a pattern match over
command lines, which would also hit the shell running the check.
"""

from __future__ import annotations

import json
import os
import select
import signal
import threading
import time

from clock import RealClock

MARKER = "PERF_NIGHTLY_RUN"
TERM_GRACE_S = 10.0
# SIGKILL cannot be ignored; this bound only guards against a stuck kernel.
KILL_WAIT_S = 30.0
CLK_TCK = os.sysconf("SC_CLK_TCK")
SAMPLE_INTERVAL_S = 1.0
TRACE_SCHEMA = 1
TRACE_NAME = "resources.jsonl"
# Every variable family of the caller that a measured process must not see.
ANALYZER_ENV_PREFIXES = ("BSL_", "EMBEDDING_")


def child_env(run_id: str, xdg_root: dict | None = None, extra: dict | None = None,
              base: dict | None = None) -> dict:
    """Environment of a measured process: no `BSL_*` variable survives (they
    change cache roots, broker use, help lookup, logging and thread counts)
    and no `EMBEDDING_*` one (they switch on the background embedding pass,
    which talks to a network service), the run marker is set, and the XDG
    roots point at the run's own dirs."""
    env = {k: v for k, v in (os.environ if base is None else base).items()
           if not k.startswith(ANALYZER_ENV_PREFIXES)}
    env[MARKER] = run_id
    for name, path in (xdg_root or {}).items():
        env[name] = path
    env.update(extra or {})
    return env


def _read(path: str) -> bytes | None:
    try:
        with open(path, "rb") as fh:
            return fh.read()
    except OSError:
        return None


def _pids(proc_root: str, own_only: bool) -> list[int]:
    uid = os.getuid()
    pids = []
    for name in os.listdir(proc_root):
        if not name.isdigit():
            continue
        if own_only:
            try:
                if os.stat(os.path.join(proc_root, name)).st_uid != uid:
                    continue
            except OSError:
                continue
        pids.append(int(name))
    return sorted(pids)


def _has_marker(pid: int, run_id: str, proc_root: str) -> bool:
    environ = _read(os.path.join(proc_root, str(pid), "environ"))
    if not environ:
        return False
    return f"{MARKER}={run_id}".encode() in environ.split(b"\0")


def _argv0_base(pid: int, proc_root: str) -> str | None:
    cmdline = _read(os.path.join(proc_root, str(pid), "cmdline"))
    if not cmdline:
        return None
    argv0 = cmdline.split(b"\0", 1)[0].decode("utf-8", "replace")
    return os.path.basename(argv0)


def tracked(run_id: str, proc_root: str = "/proc") -> list[int]:
    return [pid for pid in _pids(proc_root, own_only=True)
            if _has_marker(pid, run_id, proc_root)]


def foreign(run_id: str | None = None, proc_root: str = "/proc",
            prefix: str = "bsl-analyzer") -> list[dict]:
    """Processes whose argv[0] base name starts with `prefix` and that do not
    carry the current run's marker (any marker when no run is active)."""
    found = []
    for pid in _pids(proc_root, own_only=False):
        if pid == os.getpid():
            continue
        name = _argv0_base(pid, proc_root)
        if name is None or not name.startswith(prefix):
            continue
        if run_id is not None and _has_marker(pid, run_id, proc_root):
            continue
        found.append({"pid": pid, "name": name})
    return found


def _status_fields(pid: int, fields: tuple[str, ...], proc_root: str) -> dict[str, int | None]:
    found: dict[str, int | None] = {field: None for field in fields}
    status = _read(os.path.join(proc_root, str(pid), "status"))
    if status is None:
        return found
    for line in status.decode("ascii", "replace").splitlines():
        name, sep, rest = line.partition(":")
        if sep and name in found:
            parts = rest.split()
            if parts:
                found[name] = int(parts[0])
    return found


def _status_kb(pid: int, field: str, proc_root: str) -> int | None:
    return _status_fields(pid, (field,), proc_root)[field]


def _cpu_s(pid: int, proc_root: str) -> float | None:
    stat = _read(os.path.join(proc_root, str(pid), "stat"))
    if stat is None:
        return None
    fields = stat.decode("ascii", "replace").rsplit(")", 1)[1].split()
    # fields[0] is field 3 (state); utime and stime are fields 14 and 15.
    return (int(fields[11]) + int(fields[12])) / CLK_TCK


def _io_bytes(pid: int, proc_root: str) -> dict:
    """`read_bytes` and `write_bytes` of `/proc/<pid>/io`; a field that cannot
    be read is None (the file is readable only by the owner, and gone with the
    process)."""
    found = {"read_bytes": None, "write_bytes": None}
    text = _read(os.path.join(proc_root, str(pid), "io"))
    for line in (text or b"").decode("ascii", "replace").splitlines():
        name, _, value = line.partition(":")
        if name in found:
            try:
                found[name] = int(value)
            except ValueError:
                pass
    return found


def snapshot(run_id: str, proc_root: str = "/proc") -> dict:
    """One pass over /proc: the tracked set, its summed VmRSS and CPU."""
    pids = tracked(run_id, proc_root)
    rss = {pid: _status_kb(pid, "VmRSS", proc_root) for pid in pids}
    cpu = {pid: _cpu_s(pid, proc_root) for pid in pids}
    return {
        "pids": pids,
        "rss_kb": sum(v for v in rss.values() if v is not None),
        "rss_by_pid": {str(p): v for p, v in rss.items() if v is not None},
        "cpu_s": sum(v for v in cpu.values() if v is not None),
        "cpu_by_pid": {str(p): v for p, v in cpu.items() if v is not None},
    }


def machine_load(proc_root: str = "/proc") -> dict:
    loadavg = (_read(os.path.join(proc_root, "loadavg")) or b"").decode().split()
    running = total = None
    if len(loadavg) >= 4 and "/" in loadavg[3]:
        running, total = (int(x) for x in loadavg[3].split("/"))
    procs_running = None
    for line in (_read(os.path.join(proc_root, "stat")) or b"").decode().splitlines():
        if line.startswith("procs_running "):
            procs_running = int(line.split()[1])
    return {
        "load1": float(loadavg[0]) if loadavg else None,
        "load5": float(loadavg[1]) if len(loadavg) > 1 else None,
        "load15": float(loadavg[2]) if len(loadavg) > 2 else None,
        "runnable": running,
        "threads": total,
        "procs_running": procs_running,
    }


def machine_busy_s(proc_root: str = "/proc") -> float:
    """CPU seconds the whole machine spent busy since boot: user, nice, system,
    irq, softirq and steal of the `cpu ` line; idle and iowait are not work."""
    for line in (_read(os.path.join(proc_root, "stat")) or b"").decode().splitlines():
        if line.startswith("cpu "):
            ticks = [int(x) for x in line.split()[1:9]]
            return (ticks[0] + ticks[1] + ticks[2] + ticks[5] + ticks[6] + ticks[7]) / CLK_TCK
    raise OSError(f"{proc_root}/stat has no cpu line")


def _exited(fd: int) -> bool:
    poller = select.poll()
    poller.register(fd, select.POLLIN)
    return bool(poller.poll(0))


def stop(run_id: str, clock=None, proc_root: str = "/proc", grace: float = TERM_GRACE_S) -> dict:
    """SIGTERM the tracked set by PID, SIGKILL whatever outlives `grace`, and
    report what is left (must be nothing). A proxy can spawn a child while the
    set is being read, so the set is re-read until it comes back empty."""
    clock = clock or RealClock()
    report = {"terminated": [], "killed": [], "left": []}
    for _ in range(3):
        pids = tracked(run_id, proc_root)
        if not pids:
            break
        fds = {}
        for pid in pids:
            try:
                fds[pid] = os.pidfd_open(pid)
                os.kill(pid, signal.SIGTERM)
                report["terminated"].append(pid)
            except ProcessLookupError:
                continue
        try:
            if not clock.wait_exit(fds, grace):
                alive = [pid for pid, fd in fds.items() if not _exited(fd)]
                for pid in alive:
                    try:
                        os.kill(pid, signal.SIGKILL)
                        report["killed"].append(pid)
                    except ProcessLookupError:
                        pass
                RealClock().wait_exit({pid: fds[pid] for pid in alive}, KILL_WAIT_S)
        finally:
            for fd in fds.values():
                os.close(fd)
    report["left"] = tracked(run_id, proc_root)
    return report


class ResourceTrace:
    """The opt-in time series of one run: a JSON object per line (`header`,
    `sample`, `event`, `phase`, `footer`), written as it comes and never held in
    memory. The sampler and the run's calls share it, so a whole line is written
    under one lock. Losing the trace never fails the run: a write that fails
    closes the file and only the trace ends, with the loss in `errors`."""

    def __init__(self, path: str, header: dict, clock, wall=None):
        """`clock` gives the monotonic `t_s`, `wall` the Unix UTC `wall_s`."""
        self.path = path
        self.clock = clock
        self.wall = wall or time.time
        self.errors: list[str] = []
        self._seen: set[str] = set()
        self._lock = threading.Lock()
        self._t0 = clock.now()
        try:
            self._fh = open(path, "w", encoding="utf-8")
        except OSError as exc:
            self._fh = None
            self.errors.append(f"open: {exc}")
        self._write("header", **header, interval_s=SAMPLE_INTERVAL_S)

    def t_s(self) -> float:
        """Monotonic seconds since the trace began, on the run's clock."""
        return self.clock.now() - self._t0

    def loss(self, text: str) -> None:
        """Record a gap of the trace once, however often it repeats."""
        with self._lock:
            if text not in self._seen:
                self._seen.add(text)
                self.errors.append(text)

    def sample(self, processes: list[dict]) -> None:
        for proc in processes:
            for name, value in proc.items():
                if value is None:
                    self.loss(f"pid {proc['pid']}: {name} unreadable")
        self._write("sample", t_s=self.t_s(), processes=processes)

    def event(self, name: str, at: float | None = None, **fields) -> None:
        """An event at clock time `at` (now when omitted)."""
        t_s = self.t_s() if at is None else at - self._t0
        self._write("event", name=name, t_s=t_s, **fields)

    def phase(self, name: str, elapsed_ms: int, wall_s: float | None) -> None:
        self._write("phase", name=name, elapsed_ms=elapsed_ms, source="daemon.log", wall_s=wall_s)

    def finish(self) -> dict:
        """Write the footer, close the file, and say what the run record keeps
        of the trace — also when the footer itself could not be written.
        The series is closed before the footer, so a failed close is one of the
        footer's errors; a trace already ended by a failure gets no footer."""
        with self._lock:
            if self._fh is not None:
                self._close()
                try:
                    self._fh = open(self.path, "a", encoding="utf-8")
                except OSError as exc:
                    self.errors.append(f"open: {exc}")
            errors = list(self.errors)
        self._write("footer", status="partial" if errors else "complete", errors=errors)
        with self._lock:
            self._close()
            errors = list(self.errors)
        return {"path": os.path.basename(self.path), "status": "partial" if errors else "complete",
                "errors": errors}

    def _write(self, kind: str, **fields) -> None:
        line = {"schema": TRACE_SCHEMA, "kind": kind, "wall_s": self.wall(), **fields}
        with self._lock:
            if self._fh is None:
                return
            try:
                self._fh.write(json.dumps(line, ensure_ascii=False) + "\n")
                self._fh.flush()
            except (OSError, ValueError) as exc:
                self.errors.append(f"write: {exc}")
                self._close()

    def _close(self) -> None:
        if self._fh is None:
            return
        try:
            self._fh.close()
        except OSError as exc:
            self.errors.append(f"close: {exc}")
        self._fh = None


class Sampler:
    """1 Hz sampler of the tracked set: peak of summed RSS, the last CPU and
    the peak `VmHWM` seen per PID (so processes that exit before the end still
    count). With a `sink` (a `ResourceTrace`) every sample also goes there per
    PID, with the PID's I/O bytes; without one `/proc/<pid>/io` is never read."""

    def __init__(self, run_id: str, interval: float = SAMPLE_INTERVAL_S, proc_root: str = "/proc",
                 sink: ResourceTrace | None = None):
        self.run_id = run_id
        self.interval = interval
        self.proc_root = proc_root
        self.sink = sink
        self.peak_rss_kb = 0
        self._cpu: dict[str, float] = {}
        self._hwm: dict[str, int] = {}
        # Re-entrant: a ready snapshot calls `cpu_s` while it already holds the
        # probe lock, so the scripted machine sees readiness before busy is read.
        self._lock = threading.RLock()
        self._stop = threading.Event()
        self._load_clock = None
        self._busy = None
        self._probes: list[dict] = []
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def bind_load(self, clock, busy) -> None:
        """Read machine busy together with this sampler's own CPU. `busy` is the
        gate's `machine.busy_s`; there is no second poller beside this sampler."""
        self._load_clock = clock
        self._busy = busy

    def credit_reaped(self, pid: int, accounted: float) -> None:
        """Keep the kernel's wait4 CPU of a reaped own process. A later sample
        cannot see it, and adding the whole wait4 on top of what was already
        sampled would count that CPU twice."""
        with self._lock:
            key = str(pid)
            self._cpu[key] = max(accounted, self._cpu.get(key, 0.0))

    def sample(self) -> dict:
        with self._lock:
            snap, hwm = self._read_unlocked()
        self._emit(snap, hwm)
        return snap

    def probe(self, own: float | None = None) -> dict:
        """One consistent `(monotonic, busy_s, own_cpu_s)`. The CPU update, the
        busy read and the append share the lock, so a background probe cannot
        pair this probe's busy with another probe's CPU."""
        with self._lock:
            snap, hwm = self._read_unlocked()
            rec = self._note_unlocked(own)
        self._emit(snap, hwm)
        if rec["error"]:
            raise OSError(rec["error"])
        return rec

    def ready_snapshot(self, exclude, burned: float) -> tuple[dict, float]:
        """The readiness probe: one sample, then own CPU (`cpu_s(exclude) +
        burned`) and busy, still under the same lock."""
        with self._lock:
            snap, hwm = self._read_unlocked()
            own = self.cpu_s(exclude) + burned
            rec = self._note_unlocked(own)
        self._emit(snap, hwm)
        if rec["error"]:
            raise OSError(rec["error"])
        return rec, own

    def _read_unlocked(self) -> tuple[dict, dict]:
        # Read memory fields before `/proc/<pid>/stat` so own CPU is taken
        # immediately before `_note_unlocked` reads `/proc/stat`, minimizing
        # skew under 30+ core own load.
        pids = tracked(self.run_id, self.proc_root)
        mem = {pid: _status_fields(pid, ("VmRSS", "VmHWM"), self.proc_root) for pid in pids}
        cpu = {pid: _cpu_s(pid, self.proc_root) for pid in pids}
        rss = {pid: mem[pid]["VmRSS"] for pid in pids}
        hwm = {str(pid): mem[pid]["VmHWM"] for pid in pids}
        snap = {
            "pids": pids,
            "rss_kb": sum(v for v in rss.values() if v is not None),
            "rss_by_pid": {str(p): v for p, v in rss.items() if v is not None},
            "cpu_s": sum(v for v in cpu.values() if v is not None),
            "cpu_by_pid": {str(p): v for p, v in cpu.items() if v is not None},
        }
        self.peak_rss_kb = max(self.peak_rss_kb, snap["rss_kb"])
        for pid, val in snap["cpu_by_pid"].items():
            self._cpu[pid] = max(val, self._cpu.get(pid, 0.0))
        for pid, kb in hwm.items():
            if kb is not None:
                self._hwm[pid] = max(kb, self._hwm.get(pid, 0))
        return snap, hwm

    def _note_unlocked(self, own: float | None) -> dict:
        clock = self._load_clock
        t = clock.now() if clock is not None else time.monotonic()
        error = None
        busy = None
        if self._busy is None:
            error = "no busy reader"
        else:
            try:
                busy = self._busy()
            except OSError as exc:
                error = str(exc)
        if own is None:
            # Same account `cpu_s` reports, including a test double and the
            # wait4 credit of a reaped burner. A raw `_cpu` sum would disagree
            # with that account and look like foreign load.
            own = self.cpu_s()
        rec = {"t": t, "busy_s": busy, "own_cpu_s": own, "error": error}
        self._probes.append(rec)
        if self.sink is not None:
            self.sink.event("load_probe", at=rec["t"], busy_s=rec["busy_s"], own_cpu_s=rec["own_cpu_s"],
                            error=rec["error"], cpu_by_pid=dict(self._cpu))
        return rec

    def _emit(self, snap: dict, hwm: dict) -> None:
        if self.sink is None:
            return
        self.sink.sample([{"pid": pid, "cpu_s": snap["cpu_by_pid"].get(str(pid)),
                           "rss_kb": snap["rss_by_pid"].get(str(pid)), "hwm_kb": hwm[str(pid)],
                           **_io_bytes(pid, self.proc_root)} for pid in snap["pids"]])

    def cpu_s(self, exclude=()) -> float:
        """CPU of the set, without the PIDs in `exclude`."""
        skip = {str(pid) for pid in exclude}
        with self._lock:
            return sum(v for pid, v in self._cpu.items() if pid not in skip)

    def _loop(self) -> None:
        while not self._stop.is_set():
            try:
                if self._busy is not None:
                    self.probe()
                else:
                    self.sample()
            except OSError:
                # The probe already recorded the read error; a background
                # failure must not become a zero and must not kill the thread.
                pass
            self._stop.wait(self.interval)

    def stop(self) -> dict:
        if not self._stop.is_set():
            self._stop.set()
            self._thread.join()
            try:
                if self._busy is not None:
                    self.probe()
                else:
                    self.sample()
            except OSError:
                pass
        with self._lock:
            hwm_kb = max(self._hwm.values(), default=0)
        return {"rss_peak_kb": self.peak_rss_kb, "cpu_s": round(self.cpu_s(), 3), "hwm_kb": hwm_kb}
