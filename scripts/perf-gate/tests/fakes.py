"""Mock transport, shell and clock for the `vm.py` tests.

Nothing here talks to a cloud: `FakeHttp` answers the OpenStack calls and
records every request, so the И9 assertion (only auth/nova/cinder and the VM)
is a property of the recorded hosts, not of a comment.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import vm  # noqa: E402

AUTH_URL = "https://auth.test/v3"
NOVA_URL = "https://nova.test/v2.1/proj0001"
CINDER_URL = "https://cinder.test/v3/proj0001"
PROJECT = "proj0001"
REGION = "MS1"
TOKEN = "tok-not-a-real-token"
VM_IP = "10.0.0.5"
FLAVOR_ID = "flavor-uuid"
IMAGE_ID = "image-uuid"
IMAGE_ID_3C = "image-3c-uuid"
IMAGE_NAME_3C = "perf-gate-ubuntu24-3c-v1"
NETWORK_ID = "net-uuid"
PASSWORD = "pw-not-a-real-secret"

BASE = "v0.4.8"
BASE_SHA = "e" * 40
CANDIDATE = "40f82ed6c16415f89833cc5a2b88c1295641feb0"
HARNESS_SHA = "a" * 40
LABEL = "pilot-1"


class FakeClock:
    """Fixed wall time plus virtual monotonic time; waits advance it."""

    def __init__(self, wall: float = 1_800_000_000.0):
        self.t = 0.0
        self.base = wall
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.t

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.t += seconds

    def wall(self) -> float:
        return self.base + self.t


class FakeHttp:
    def __init__(self):
        self.routes: list = []
        self.log: list[dict] = []
        self.hosts: list[str] = []
        self.intercept = None

    def on(self, method: str, pattern: str, handler) -> None:
        self.routes.append((method, re.compile(pattern + "$"), handler))

    def request(self, method: str, url: str, body=None, headers=None) -> vm.Reply:
        parts = urllib.parse.urlsplit(url)
        entry = {"method": method, "url": url, "path": parts.path, "body": body,
                 "headers": dict(headers or {})}
        self.log.append(entry)
        self.hosts.append(parts.netloc)
        hooked = self.intercept(entry) if self.intercept else None
        if hooked is not None:
            return hooked
        for wanted, pattern, handler in self.routes:
            match = pattern.match(parts.path)
            if wanted != method or not match:
                continue
            reply = handler(body, *match.groups())
            return reply if isinstance(reply, vm.Reply) else vm.Reply(*reply)
        raise AssertionError(f"no route for {method} {url}")

    def paths(self) -> list[tuple[str, str]]:
        return [(entry["method"], entry["path"]) for entry in self.log]

    def bodies(self, method: str, suffix: str) -> list[dict]:
        return [entry["body"] for entry in self.log
                if entry["method"] == method and entry["path"].endswith(suffix)]


class CloudState:
    """The resources a fake cloud holds; tests seed it to fake ages and leftovers."""

    def __init__(self, clock: FakeClock):
        self.clock = clock
        self.volumes: dict[str, dict] = {}
        self.servers: dict[str, dict] = {}
        self.seq = 0
        self.flavor = "STD3-16-32"
        self.image = "perf-gate-ubuntu24-20261213"
        self.image_status = 200

    def add_server(self, name: str, age_h: float = 0.0, status: str = "ACTIVE") -> str:
        self.seq += 1
        sid = f"srv-{self.seq}"
        self.servers[sid] = {"id": sid, "name": name, "status": status,
                             "created_at": vm.iso_utc(self.clock.wall() - age_h * 3600.0),
                             "addresses": {"net": [{"version": 4, "addr": VM_IP,
                                                    "OS-EXT-IPS:type": "fixed"}]}}
        return sid

    def add_volume(self, name: str, age_h: float = 0.0, status: str = "available") -> str:
        self.seq += 1
        vid = f"vol-{self.seq}"
        self.volumes[vid] = {"id": vid, "name": name, "status": status,
                             "created_at": vm.iso_utc(self.clock.wall() - age_h * 3600.0)}
        return vid


def catalog() -> dict:
    return {"token": {"catalog": [
        {"type": "compute", "name": "nova", "endpoints": [
            {"interface": "public", "region": REGION, "url": NOVA_URL}]},
        {"type": "volumev3", "name": "cinder", "endpoints": [
            {"interface": "public", "region": REGION, "url": CINDER_URL}]},
    ]}}


def install_cloud(http: FakeHttp, state: CloudState) -> None:
    p = re.escape
    nova = p(urllib.parse.urlsplit(NOVA_URL).path)
    cinder = p(urllib.parse.urlsplit(CINDER_URL).path)

    http.on("POST", p("/v3/auth/tokens"),
            lambda body, *groups: vm.Reply(201, catalog(), {"X-Subject-Token": TOKEN}))

    def create_volume(body, *groups):
        vid = state.add_volume(body["volume"]["name"], status="creating")
        return vm.Reply(202, {"volume": dict(state.volumes[vid])})

    def get_volume(vid):
        volume = state.volumes.get(vid)
        if volume is None:
            return vm.Reply(404, {"message": "gone"})
        if volume.get("status") == "creating":
            volume["status"] = "available"
        return vm.Reply(200, {"volume": volume})

    def delete_volume(vid):
        existed = state.volumes.pop(vid, None) is not None
        return vm.Reply(204) if existed else vm.Reply(404, {"message": "gone"})

    http.on("POST", cinder + r"/volumes", create_volume)
    http.on("GET", cinder + r"/volumes",
            lambda body, *groups: vm.Reply(200, {"volumes": list(state.volumes.values())}))
    http.on("GET", cinder + r"/volumes/([^/]+)", lambda body, vid: get_volume(vid))
    http.on("DELETE", cinder + r"/volumes/([^/]+)", lambda body, vid: delete_volume(vid))

    def create_server(body, *groups):
        sid = state.add_server(body["server"]["name"], status="BUILD")
        return vm.Reply(202, {"server": {"id": sid, "name": body["server"]["name"],
                                         "adminPass": "admin-not-a-real-secret"}})

    def get_server(sid):
        server = state.servers.get(sid)
        if server is None:
            return vm.Reply(404, {"message": "gone"})
        if server.get("status") == "BUILD":
            server["status"] = "ACTIVE"
        return vm.Reply(200, {"server": server})

    def delete_server(sid):
        existed = state.servers.pop(sid, None) is not None
        return vm.Reply(204) if existed else vm.Reply(404, {"message": "gone"})

    http.on("POST", nova + r"/servers", create_server)
    http.on("GET", nova + r"/servers",
            lambda body, *groups: vm.Reply(200, {"servers": list(state.servers.values())}))
    http.on("GET", nova + r"/servers/([^/]+)", lambda body, sid: get_server(sid))
    http.on("DELETE", nova + r"/servers/([^/]+)", lambda body, sid: delete_server(sid))
    http.on("GET", nova + r"/flavors/([^/]+)",
            lambda body, fid: vm.Reply(200, {"flavor": {"id": fid, "name": state.flavor,
                                                          "vcpus": 16, "ram": 32768}}))
    http.on("GET", nova + r"/images/([^/]+)",
            lambda body, iid: (vm.Reply(state.image_status, {"image": {"id": iid, "name": state.image}})
                               if state.image_status == 200
                               else vm.Reply(state.image_status, {"message": "not found"})))


class FakeShell:
    """Records argv; a rule may answer by marker, a callable effect, or default ok."""

    def __init__(self):
        self.rules: list[tuple] = []
        self.commands: list[list[str]] = []
        self.envs: list[dict | None] = []
        self.inputs: list[str | None] = []
        self.sessions: list[bool] = []
        self.default = subprocess.CompletedProcess([], 0, "", "")

    def on(self, marker: str, stdout: str = "", returncode: int = 0, stderr: str = "",
           effect=None) -> None:
        self.rules.append((marker, stdout, returncode, stderr, effect))

    def first(self, marker: str, stdout: str = "", returncode: int = 0, stderr: str = "",
              effect=None) -> None:
        """A rule that wins over the fixture defaults."""
        self.rules.insert(0, (marker, stdout, returncode, stderr, effect))

    def run(self, argv: list[str], timeout: float | None = None, input=None, env=None,
            start_new_session=False):
        joined = " ".join(argv)
        self.commands.append(argv)
        self.envs.append(env)
        self.inputs.append(input)
        self.sessions.append(start_new_session)
        for marker, stdout, returncode, stderr, effect in self.rules:
            if marker in joined:
                if effect is not None:
                    result = effect(argv)
                    if isinstance(result, tuple):
                        returncode, stdout = result
                    else:
                        stdout = result
                return subprocess.CompletedProcess(argv, returncode, stdout, stderr)
        return subprocess.CompletedProcess(argv, self.default.returncode, self.default.stdout,
                                           self.default.stderr)

    def joined(self) -> str:
        return "\n".join(" ".join(argv) for argv in self.commands)

    def find(self, marker: str) -> list[list[str]]:
        return [argv for argv in self.commands if marker in " ".join(argv)]


def base_env(data_dir: str, key_path: str, image_3c: str | None = None) -> dict:
    env = {
        "OS_AUTH_URL": AUTH_URL,
        "OS_USERNAME": "perf",
        "OS_PASSWORD": PASSWORD,
        "OS_PROJECT_ID": PROJECT,
        "OS_REGION_NAME": REGION,
        "PERF_GATE_FLAVOR_ID": FLAVOR_ID,
        "PERF_GATE_IMAGE_ID": IMAGE_ID,
        "PERF_GATE_NETWORK_ID": NETWORK_ID,
        "PERF_GATE_KEY_NAME": "arch-itrous",
        "PERF_GATE_SSH_KEY": key_path,
        "PERF_GATE_DATA": data_dir,
    }
    if image_3c is not None:
        env["PERF_GATE_3C_IMAGE_ID"] = image_3c
    return env


def toml_manifest(entries: list[dict]) -> str:
    lines = ['[platform_help]\nsource = "external"\npath = "/opt/perf-gate/help.json"\n']
    for entry in entries:
        lines.append("[[corpus]]")
        lines.extend(f"{key} = {json.dumps(value)}" for key, value in entry.items())
        lines.append("")
    return "\n".join(lines)


def local_data_dir(home: str) -> str:
    return os.path.join(home, ".pio", "jobs", "perf-nightly", "data")


def local_config_path(home: str) -> str:
    return os.path.join(local_data_dir(home), "configs", "doc3.toml")


def write_local_inputs(home: str, entries: list[dict], doc3_config: str) -> dict:
    data = local_data_dir(home)
    os.makedirs(os.path.join(data, "configs"), exist_ok=True)
    config = local_config_path(home)
    with open(config, "w", encoding="utf-8") as fh:
        fh.write(doc3_config)
    manifest = os.path.join(data, "corpora.toml")
    with open(manifest, "w", encoding="utf-8") as fh:
        fh.write(toml_manifest(entries))
    return {"data": data, "config": config, "manifest": manifest,
            "sha256": hashlib.sha256(doc3_config.encode()).hexdigest()}


class Bench:
    """A controller wired to the mocks, plus the state both sides share."""

    def __init__(self, root: str):
        self.root = root
        self.data_dir = os.path.join(root, "remote")
        self.key_path = os.path.join(root, "arch-itrous")
        with open(self.key_path, "w", encoding="utf-8") as fh:
            fh.write("not a real key\n")
        self.env = base_env(self.data_dir, self.key_path)
        self.settings = vm.Settings(self.env)
        self.http = FakeHttp()
        self.shell = FakeShell()
        self.clock = FakeClock()
        self.cloud = CloudState(self.clock)
        install_cloud(self.http, self.cloud)
        self._install_shell()

    def env_settings(self, **extra) -> vm.Settings:
        return vm.Settings({**self.env, **extra})

    def make(self, settings=None) -> vm.Controller:
        return vm.Controller(settings or self.settings, http=self.http, shell=self.shell, clock=self.clock)

    def _install_shell(self) -> None:
        self.shell.on("rev-parse --verify refs/tags/", stdout=BASE_SHA + "\n")
        self.shell.on(f"--verify {CANDIDATE}^{{commit}}", stdout=CANDIDATE + "\n")
        self.shell.on("for-each-ref --contains",
                      stdout=f"{CANDIDATE} commit\trefs/remotes/origin/develop\n")
        self.shell.on("tag --points-at", stdout="")
        self.shell.on("rev-parse HEAD", stdout=HARNESS_SHA + "\n")
        self.shell.on("remote get-url origin", stdout="https://example.test/repo.git\n")
        self.shell.on("test -d /opt/perf-gate/src", stdout="yes\n")

    # `up` needs a VM ip and an SSH that answers; every other command is a no-op.
    def up(self, label: str = LABEL, run: str = "20112", attempt: str = "1") -> vm.Controller:
        controller = self.make()
        self.up_output = io.StringIO()
        with contextlib.redirect_stdout(self.up_output):
            controller.up(label, run, attempt)
        return controller


def state_path(root: str, label: str = LABEL) -> str:
    return os.path.join(root, "remote", label, "state.json")


def read_state(root: str, label: str = LABEL) -> dict:
    with open(state_path(root, label), encoding="utf-8") as fh:
        return json.load(fh)
