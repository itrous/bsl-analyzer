#!/usr/bin/env python3
"""One perf-gate run on an ephemeral VK Cloud VM, driven from the home machine.

The home machine only orchestrates: it creates a volume and a server through
the OpenStack API, delivers the harness over rsync, waits, copies the gate pair
back and deletes both resources. The measurement itself runs on the VM inside
`env -i`, so neither the caller's environment nor the caller's load reaches it.

Two seams keep this testable without a cloud: `Http` (every request) and
`Shell` (git, rsync, ssh). Tests replace both and assert on what was sent.

Codes: 0 pass, 1 block, 2 incomplete, 3 preparation or transport error.
"""

from __future__ import annotations

import argparse
import datetime
import fcntl
import hashlib
import json
import os
import re
import shlex
import signal
import stat
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SCRIPTS = os.path.join(REPO, "scripts")
DEFAULT_DATA = "~/.pio/jobs/perf-nightly/remote"

# The image and the flavor are the platform of the record: the same pair must
# give the same fingerprint, so both names are asserted against these constants.
FLAVOR_NAME = "STD3-16-32"
IMAGE_NAME = "perf-gate-ubuntu24-20261213"
IMAGE_NAME_3C = "perf-gate-ubuntu24-3c-v1"
IMAGE_ID_3C_ENV = "PERF_GATE_3C_IMAGE_ID"
NOVA_VERSION = "2.42"
VOLUME_TYPE = "ceph-ssd"
VOLUME_SIZE_GB = 40
AVAILABILITY_ZONE = "MS1"

REMOTE_SRC = "/opt/perf-gate/src"
REMOTE_DATA = "/opt/perf-gate/data"
BASELINE_NAME = "baseline-vkcloud.json"
REMOTE_ERP = "/opt/perf-gate/erp-at-9469321"
REMOTE_CORPORA = "/opt/perf-gate/corpora.toml"
REMOTE_DOC3_CONFIG = "/opt/perf-gate/configs/doc3.toml"
REMOTE_SOURCE_LAYOUT = {"erp": REMOTE_ERP, "doc3": "/opt/perf-gate/doc3.git",
                       "crm": "/opt/perf-gate/crm.git"}
REMOTE_CONFIG_LAYOUT = {"doc3": REMOTE_DOC3_CONFIG}
EXTRA_CORPUS_IDS = ("erp", "doc3", "crm")
LOCAL_CORPORA = "~/.pio/jobs/perf-nightly/data/corpora.toml"
VM_USER = "ubuntu"
VM_HOME = "/home/ubuntu"
REMOTE_PATH = "/home/ubuntu/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
REMOTE_LANG = "C.UTF-8"

HARNESS_DIRS = ("perf-nightly", "lsp-bench")
REQUIRED_ENV = ("OS_AUTH_URL", "OS_USERNAME", "OS_PASSWORD", "OS_PROJECT_ID", "OS_REGION_NAME",
                "PERF_GATE_FLAVOR_ID", "PERF_GATE_IMAGE_ID", "PERF_GATE_NETWORK_ID")
# `clouds.yaml` field names for the `OS_*` variables this controller needs.
CLOUDS_KEYS = {"OS_AUTH_URL": "auth_url", "OS_USERNAME": "username", "OS_PASSWORD": "password",
               "OS_PROJECT_ID": "project_id", "OS_REGION_NAME": "region_name",
               "OS_USER_DOMAIN_NAME": "user_domain_name", "OS_PROJECT_DOMAIN_NAME": "project_domain_name"}
SECRET_ENV = ("OS_PASSWORD",)

TAG_RE = re.compile(r"v\d+\.\d+\.\d+")
SHA_RE = re.compile(r"[0-9a-fA-F]{40}")
LABEL_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*")
# A leaked resource costs money until it is picked up: 6 h for a gate attempt,
# 18 h for a preparation session, both well under the 7 h / 19 h rent limits.
SWEEP_PREFIXES = {"perf-gate-": 6.0, "perf-prep-": 18.0}

POLL_S = 5.0
UP_TIMEOUT_S = 20 * 60.0
SSH_TIMEOUT_S = 300.0
GATE_TIMEOUT_S = 180 * 60.0
RUN_TIMEOUT_S = 180 * 60.0
DOWN_TIMEOUT_S = 30 * 60.0

STATE_SCHEMA = 1
RUN_SCHEMA = 1


class Failure(Exception):
    """A named refusal. `reason` is the word printed after `preparation:`."""

    def __init__(self, reason: str, detail: str = ""):
        self.reason = reason
        self.detail = detail
        super().__init__(f"{reason}: {detail}" if detail else reason)


class Reply:
    """One HTTP reply: status, decoded JSON body and the headers we read."""

    def __init__(self, status: int, body=None, headers=None):
        self.status = status
        self.body = body
        self.headers = dict(headers or {})


class Clock:
    """Time seam: monotonic for waits, wall for ages and timestamps."""

    def monotonic(self) -> float:
        return time.monotonic()

    def sleep(self, seconds: float) -> None:
        time.sleep(seconds)

    def wall(self) -> float:
        return time.time()


def iso_utc(ts: float | None = None) -> str:
    moment = datetime.datetime.fromtimestamp(time.time() if ts is None else ts, datetime.timezone.utc)
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_iso(text: str) -> float | None:
    if not text:
        return None
    try:
        moment = datetime.datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=datetime.timezone.utc)
    return moment.timestamp()


def write_json(path: str, payload: dict) -> None:
    """Write through a temporary file: a killed process must not truncate `state.json`.

    The state file is the only record of the resource ids, so a half-written
    file would make both the automatic `down` and the documented manual
    `down --state` impossible.
    """
    directory = os.path.dirname(os.path.abspath(path))
    os.makedirs(directory, exist_ok=True)
    temporary = f"{path}.tmp{os.getpid()}"
    try:
        with open(temporary, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, ensure_ascii=False, indent=2, sort_keys=True)
            fh.write("\n")
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def read_json(path: str):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def sha256_file(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _dir_file_bytes(path: str) -> bytes:
    """Bytes a delivered harness file contributes without blocking on or
    dereferencing links and special files: regular files keep their raw bytes,
    links hash their target and other nodes hash their type."""
    try:
        info = os.lstat(path)
    except OSError:
        return b"\0missing"
    if stat.S_ISLNK(info.st_mode):
        try:
            target = os.readlink(path)
        except OSError:
            target = ""
        return b"\0link:" + os.fsencode(target)
    if not stat.S_ISREG(info.st_mode):
        return b"\0special:" + str(stat.S_IFMT(info.st_mode)).encode()
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(path, flags)
    except OSError:
        return b"\0unreadable"
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return b"\0special"
        chunks = []
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    except OSError:
        return b"\0unreadable"
    finally:
        os.close(fd)


def sha256_dir(path: str) -> str:
    """One digest over the delivered harness: relative names and contents.

    Bytecode caches are skipped: they are produced on the VM and would make the
    digest differ between two deliveries of the same source. Links and special
    files are described by their own node instead of blocking on or following
    them, so a broken small row reaches the VM and fails there with a reason.
    """
    if not os.path.isdir(path):
        return "absent"
    digest = hashlib.sha256()
    for root, dirs, files in os.walk(path):
        dirs[:] = sorted(d for d in dirs if d != "__pycache__")
        for name in sorted(files):
            if name.endswith(".pyc"):
                continue
            full = os.path.join(root, name)
            digest.update(os.path.relpath(full, path).encode())
            digest.update(b"\0")
            digest.update(_dir_file_bytes(full))
    return digest.hexdigest()


def strip_comment(line: str) -> str:
    """Drop a YAML comment: `#` counts only outside quotes and after whitespace."""
    quote = None
    for index, char in enumerate(line):
        if quote:
            if char == quote:
                quote = None
        elif char in "'\"":
            quote = char
        elif char == "#" and (index == 0 or line[index - 1] in " \t"):
            return line[:index]
    return line.rstrip()


def read_clouds(name: str, path: str) -> dict:
    """The `clouds.<name>` scalars of `clouds.yaml`, at any nesting depth.

    `openstacksdk` keeps `auth_url`/`username`/`password`/`project_id` under
    `auth:` while `region_name` sits one level up, and the indentation is
    whatever the tool that wrote the file chose. Keys are matched by name, so a
    scalar at any depth inside the chosen cloud block is read and containers
    (`auth:`) are skipped; anchors, lists and block scalars are outside what a
    controller needs to read a cloud entry.
    """
    values: dict = {}
    section = None
    try:
        with open(path, encoding="utf-8") as fh:
            for raw in fh:
                line = strip_comment(raw)
                if not line.strip():
                    continue
                indent = len(line) - len(line.lstrip())
                key, sep, value = line.strip().partition(":")
                if section is None:
                    if key.strip() == name and not value.strip():
                        section = indent
                    continue
                if indent <= section:
                    section = indent if key.strip() == name and not value.strip() else None
                    continue
                if sep and value.strip():
                    values[key.strip()] = value.strip().strip("'\"")
    except OSError:
        return {}
    return values


class Settings:
    """Everything the controller is configured with, from the caller's env."""

    def __init__(self, env: dict | None = None):
        self.env = dict(os.environ if env is None else env)
        if self.env.get("OS_CLOUD") and not self.env.get("OS_AUTH_URL"):
            path = self.env.get("OS_CLIENT_CONFIG_FILE") or os.path.expanduser(
                "~/.config/openstack/clouds.yaml")
            for key, field in CLOUDS_KEYS.items():
                value = read_clouds(self.env["OS_CLOUD"], path).get(field)
                if value and not self.env.get(key):
                    self.env[key] = value
        self.image_3c = IMAGE_ID_3C_ENV in self.env
        if self.image_3c:
            value = self.env.get(IMAGE_ID_3C_ENV)
            self.env["PERF_GATE_IMAGE_ID"] = value if isinstance(value, str) and value.strip() else ""
        self.image_name = IMAGE_NAME_3C if self.image_3c else IMAGE_NAME

    def value(self, name: str, default: str | None = None) -> str | None:
        return self.env.get(name) or default

    def missing(self) -> list[str]:
        missing = []
        for name in REQUIRED_ENV:
            if name == "PERF_GATE_IMAGE_ID" and self.image_3c:
                value = self.env.get(IMAGE_ID_3C_ENV)
                if not (isinstance(value, str) and value.strip()):
                    missing.append(IMAGE_ID_3C_ENV)
            elif not self.env.get(name):
                missing.append(name)
        return missing

    def scrub(self, text: str) -> str:
        for name in SECRET_ENV:
            secret = self.env.get(name)
            if secret:
                text = text.replace(secret, "***")
        return re.sub(r"([a-zA-Z][a-zA-Z0-9+.-]*://)[^/?#\s]*@", r"\1***@", text)

    @property
    def ssh_key(self) -> str:
        return os.path.expanduser(self.value("PERF_GATE_SSH_KEY", "~/.ssh/arch-itrous"))

    @property
    def data_dir(self) -> str:
        return os.path.expanduser(self.value("PERF_GATE_DATA", DEFAULT_DATA))

    @property
    def key_name(self) -> str:
        return self.value("PERF_GATE_KEY_NAME", "arch-itrous")

    @property
    def security_groups(self) -> list[str]:
        raw = self.value("PERF_GATE_SECURITY_GROUPS", "")
        return [name.strip() for name in raw.split(",") if name.strip()]


class Http:
    """The only place that touches the network; tests replace it wholesale."""

    def __init__(self, timeout: float = 60.0):
        self.timeout = timeout
        self.hosts: list[str] = []

    def request(self, method: str, url: str, body=None, headers=None) -> Reply:
        self.hosts.append(urllib.parse.urlsplit(url).netloc)
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(url, data=data, method=method)
        for name, value in (headers or {}).items():
            request.add_header(name, value)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                raw = response.read()
                return Reply(response.status, json.loads(raw) if raw else None, response.headers)
        except urllib.error.HTTPError as exc:
            raw = exc.read()
            try:
                parsed = json.loads(raw) if raw else None
            except ValueError:
                parsed = None
            return Reply(exc.code, parsed, exc.headers)
        except OSError as exc:
            # A transport failure must not skip the cleanup: every caller treats
            # status 0 as a failed call, `down` keeps polling instead of raising.
            return Reply(0, {"message": f"transport: {exc}"})


class Cloud:
    """Keystone plus the two services this controller uses: nova and cinder."""

    TYPES = {"compute": ("compute",), "volume": ("volumev3", "volume")}

    def __init__(self, settings: Settings, http: Http):
        self.settings = settings
        self.http = http
        self.token: str | None = None
        self.endpoints: dict = {}

    def authenticate(self) -> None:
        user_domain = self.settings.value("OS_USER_DOMAIN_NAME", "Default")
        project_domain = self.settings.value("OS_PROJECT_DOMAIN_NAME", "Default")
        body = {"auth": {"identity": {"methods": ["password"], "password": {"user": {
            "name": self.settings.value("OS_USERNAME"),
            "domain": {"name": user_domain},
            "password": self.settings.value("OS_PASSWORD")}}},
            "scope": {"project": {"id": self.settings.value("OS_PROJECT_ID"),
                                  "domain": {"name": project_domain}}}}}
        url = (self.settings.value("OS_AUTH_URL") or "").rstrip("/") + "/auth/tokens"
        reply = self.http.request("POST", url, body)
        if reply.status not in (200, 201) or not reply.body:
            raise Failure("auth_failed", f"keystone returned {reply.status}: {message(reply)}")
        token = reply.headers.get("X-Subject-Token") or (reply.body.get("token") or {}).get("id")
        if not token:
            raise Failure("auth_failed", "keystone reply carries no token")
        self.token = token
        self.endpoints = self._endpoints(reply.body)
        for service in ("compute", "volume"):
            if service not in self.endpoints:
                raise Failure("auth_failed", f"catalog has no {service} endpoint")

    def _endpoints(self, body: dict) -> dict:
        region = self.settings.value("OS_REGION_NAME")
        found: dict = {}
        for entry in (body.get("token") or {}).get("catalog") or []:
            for service, types in self.TYPES.items():
                if entry.get("type") not in types or service in found:
                    continue
                endpoints = entry.get("endpoints") or []
                chosen = ([e for e in endpoints
                           if e.get("interface") == "public" and e.get("region") == region]
                          or [e for e in endpoints if e.get("interface") == "public"]
                          or endpoints)
                if chosen and chosen[0].get("url"):
                    found[service] = chosen[0]["url"].rstrip("/")
        return found

    def call(self, service: str, method: str, path: str, body=None) -> Reply:
        # A Keystone token can expire between `up` and `down` an hour or two
        # later; a 401 means "authenticate again", not "the resource is still
        # there", and `down` would otherwise report both resources as left.
        for attempt in (1, 2):
            if self.token is None:
                self.authenticate()
            headers = {"X-Auth-Token": self.token}
            if service == "compute":
                headers["X-OpenStack-Nova-API-Version"] = NOVA_VERSION
            reply = self.http.request(method, self.endpoints[service] + path, body, headers)
            if reply.status != 401 or attempt == 2:
                return reply
            self.token = None
        raise AssertionError("unreachable")

    def create_volume(self, name: str) -> dict:
        body = {"volume": {"name": name, "size": VOLUME_SIZE_GB, "volume_type": VOLUME_TYPE,
                           "imageRef": self.settings.value("PERF_GATE_IMAGE_ID"),
                           "availability_zone": AVAILABILITY_ZONE}}
        reply = self.call("volume", "POST", "/volumes", body)
        volume = (reply.body or {}).get("volume")
        if reply.status not in (200, 202) or not volume:
            raise Failure("volume_rejected", f"{reply.status}: {message(reply)}")
        return volume

    def create_server(self, name: str, volume_id: str) -> dict:
        server = {"name": name, "flavorRef": self.settings.value("PERF_GATE_FLAVOR_ID"),
                  "key_name": self.settings.key_name,
                  "networks": [{"uuid": self.settings.value("PERF_GATE_NETWORK_ID")}],
                  "block_device_mapping_v2": [{"boot_index": 0, "uuid": volume_id,
                                               "source_type": "volume", "destination_type": "volume",
                                               "delete_on_termination": True}]}
        if self.settings.security_groups:
            server["security_groups"] = [{"name": group} for group in self.settings.security_groups]
        reply = self.call("compute", "POST", "/servers", {"server": server})
        created = (reply.body or {}).get("server")
        if reply.status not in (200, 202) or not created:
            raise Failure("server_rejected", f"{reply.status}: {message(reply)}")
        # `adminPass` is a credential: it stays out of the state file and logs.
        return {key: created[key] for key in ("id", "name") if key in created}


def message(reply: Reply) -> str:
    body = reply.body if isinstance(reply.body, dict) else {}
    for key in ("message", "error", "details"):
        if isinstance(body.get(key), str):
            return body[key]
    for value in body.values():
        if isinstance(value, dict) and isinstance(value.get("message"), str):
            return value["message"]
    return "no message" if not body else json.dumps(body, ensure_ascii=False)[:400]


class Shell:
    """Local executables: git, rsync, ssh. Tests replace it and record argv."""

    def run(self, argv: list[str], timeout: float | None = None, input: str | None = None,
            env: dict | None = None, start_new_session: bool = False):
        if not start_new_session:
            return subprocess.run(argv, capture_output=True, text=True, timeout=timeout,
                                  input=input, env=env)
        with subprocess.Popen(argv, stdin=subprocess.PIPE if input is not None else None,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                              env=env, start_new_session=True) as process:
            try:
                stdout, stderr = process.communicate(input=input, timeout=timeout)
            except subprocess.TimeoutExpired:
                self._kill_group(process)
                try:
                    stdout, stderr = process.communicate(timeout=1.0)
                except subprocess.TimeoutExpired:
                    stdout, stderr = "", ""
                raise subprocess.TimeoutExpired(argv, timeout or 0.0,
                                                output=stdout, stderr=stderr) from None
            except BaseException:
                self._kill_group(process)
                process.wait()
                raise
            return subprocess.CompletedProcess(argv, process.returncode, stdout, stderr)

    @staticmethod
    def _kill_group(process) -> None:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            process.kill()


def server_ip(server: dict) -> str | None:
    best = None
    for entries in (server.get("addresses") or {}).values():
        for entry in entries or []:
            if entry.get("version") != 4 or not entry.get("addr"):
                continue
            fixed = entry.get("OS-EXT-IPS:type") == "fixed"
            if best is None or (fixed and not best[0]):
                best = (fixed, entry["addr"])
    return best[1] if best else None


def gate_env() -> dict:
    """The whole environment the harness may see.

    Anything else the caller has is dropped by `env -i`: `procs.child_env`
    keeps every non-`BSL_*` variable, so without this boundary the caller's
    variables would reach the measured MCP server.
    """
    return {"PATH": REMOTE_PATH, "HOME": VM_HOME, "LANG": REMOTE_LANG,
            "TMPDIR": f"{REMOTE_DATA}/tmp"}


def gate_command(base: str, candidate: str, label: str, cloud_extras: bool = False) -> str:
    """The remote command: `env -i` and exactly the allowlist."""
    tokens = ["env", "-i", *(f"{name}={value}" for name, value in gate_env().items()),
              "python3", "-B", f"{REMOTE_SRC}/scripts/perf-nightly/perf_nightly.py", "gate",
              "--data-dir", REMOTE_DATA, "--base", base, "--candidate", candidate,
              "--label", label, "--baseline", f"{REMOTE_DATA}/{BASELINE_NAME}"]
    if cloud_extras:
        tokens.append("--cloud-extras")
    return " ".join(tokens)


def _read_local_file(path: str) -> bytes:
    """Read a home input only when it is a regular file, never blocking on a
    FIFO or device and never traversing a symlink."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise OSError("not a regular file")
        chunks = []
        while True:
            chunk = os.read(fd, 1 << 20)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def _manifest_projection(data: bytes | str) -> dict | None:
    """Corpus entries by id, read only with tomllib: no shared manifest
    validation and no labels or paths beyond the compared fields."""
    try:
        raw = tomllib.loads(data.decode("utf-8") if isinstance(data, bytes) else data)
    except (UnicodeDecodeError, tomllib.TOMLDecodeError, ValueError):
        return None
    if not isinstance(raw, dict) or not isinstance(raw.get("corpus"), list):
        return None
    found: dict[str, list[dict]] = {}
    for entry in raw["corpus"]:
        if not isinstance(entry, dict):
            return None
        ident = entry.get("id")
        if isinstance(ident, str):
            found.setdefault(ident, []).append(entry)
    return found


class Controller:
    """Subcommands over one attempt: state, cloud, shell and a clock."""

    def __init__(self, settings: Settings, http=None, shell=None, clock=None, cloud=None):
        self.settings = settings
        self.clock = clock or Clock()
        self.shell = shell or Shell()
        self.http = http or Http()
        self.cloud = cloud or Cloud(settings, self.http)
        self.out_dir = ""
        self.state: dict = {}
        self.state_path = ""
        self.deadline: float | None = None

    # ---------------------------------------------------------------- paths

    def attempt_dir(self, label: str) -> str:
        return os.path.join(self.settings.data_dir, label)

    def known_hosts(self) -> str:
        return os.path.join(self.out_dir, "known_hosts")

    def _open(self, label: str, state_path: str | None = None) -> None:
        self.out_dir = self.attempt_dir(label) if label else ""
        self.state_path = state_path or (os.path.join(self.out_dir, "state.json") if self.out_dir else "")
        if self.state_path and os.path.isfile(self.state_path):
            try:
                self.state = read_json(self.state_path)
            except (OSError, ValueError) as exc:
                raise Failure("state_invalid", f"{self.state_path}: {exc}") from None
        else:
            self.state = {"schema": STATE_SCHEMA}

    def _load(self, label: str, state_path: str | None = None) -> dict:
        self._open(label, state_path)
        if not self.state.get("volume") and not self.state.get("server"):
            raise Failure("no_state", f"{self.state_path}: run `up` first or pass --state")
        if not (self.state.get("server") or {}).get("ip"):
            raise Failure("no_ip", f"{self.state_path}: `up` got no address; "
                                   f"`vm.py down --label {label}` removes the pair")
        return self.state

    def _write_state(self) -> None:
        os.makedirs(self.out_dir, exist_ok=True)
        self.state["schema"] = STATE_SCHEMA
        self.state["updated_at"] = iso_utc(self.clock.wall())
        write_json(self.state_path, self.state)

    def _write_run(self, payload: dict) -> None:
        write_json(os.path.join(self.out_dir, "run.json"), payload)

    def _finalise_run(self, code: int, down_rc: int) -> None:
        """Make `run.json` agree with the exit code: a leftover resource is not a pass."""
        path = os.path.join(self.out_dir, "run.json")
        if not os.path.isfile(path):
            return
        payload = read_json(path)
        payload.update({"code": code, "cleanup": "gone" if down_rc == 0 else "left",
                        "finished_at": iso_utc(self.clock.wall())})
        self._write_run(payload)

    # ------------------------------------------------------------------ git

    def git(self, argv: list[str]):
        return self.shell.run(["git", "-C", REPO] + argv, timeout=120)

    def fetch_origin(self):
        env = dict(os.environ)
        env["GIT_TERMINAL_PROMPT"] = "0"
        env["GIT_ASKPASS"] = "/bin/false"
        env["SSH_ASKPASS"] = "/bin/false"
        env["SSH_ASKPASS_REQUIRE"] = "never"
        # No controlling terminal: an SSH passphrase or host-key prompt cannot
        # block the fetch, while GIT_SSH_COMMAND/GIT_SSH/core.sshCommand stay intact.
        # Explicit heads refspec ignores a narrowed remote.origin.fetch.
        return self.shell.run(["git", "-C", REPO, "fetch", "--quiet", "--prune", "origin",
                               "+refs/heads/*:refs/remotes/origin/*"],
                              timeout=120, input="", env=env, start_new_session=True)

    # ------------------------------------------------------------------ ssh

    def ssh_options(self) -> list[str]:
        return ["ssh", "-i", self.settings.ssh_key, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
                "-o", "StrictHostKeyChecking=accept-new",
                "-o", f"UserKnownHostsFile={self.known_hosts()}", "-o", "ConnectTimeout=10"]

    def ssh(self, ip: str, command: str, timeout: float | None = None):
        argv = [*self.ssh_options(), f"{VM_USER}@{ip}", command]
        return self.shell.run(argv, timeout=timeout)

    def rsync(self, source: str, target: str, extra: list[str] | None = None):
        # A trailing slash on the source is load-bearing: it copies the
        # directory contents into the target instead of nesting the directory.
        argv = ["rsync", "-a", "-e", shlex.join(self.ssh_options()), *(extra or []), source, target]
        return self.shell.run(argv, timeout=UP_TIMEOUT_S)

    def _corpora_diff(self, ip: str) -> list[str]:
        """Drift between the home input manifest/config and the image projection.
        Comparison is diagnostic: manifests, stderr and config bytes stay out of
        stdout and state; an unreadable source is named rather than a match."""
        diffs: list[str] = []
        local = None
        try:
            local = _manifest_projection(_read_local_file(os.path.expanduser(LOCAL_CORPORA)))
        except Exception:
            local = None
        if local is None:
            diffs.append("local.unverified")
        local_config_sha = None
        if local is not None:
            entries = local.get("doc3") or []
            if len(entries) == 1:
                config_path = entries[0].get("config")
                if isinstance(config_path, str) and config_path:
                    try:
                        local_config_sha = hashlib.sha256(_read_local_file(config_path)).hexdigest()
                    except Exception:
                        local_config_sha = None
                if local_config_sha is None:
                    diffs.append("doc3.config_unverified")
        remote = None
        try:
            reply = self.ssh(ip, f"cat {REMOTE_DATA}/corpora.toml", timeout=UP_TIMEOUT_S)
            if reply.returncode == 0:
                remote = _manifest_projection(reply.stdout)
        except Exception:
            remote = None
        if remote is None:
            diffs.append("remote.unverified")
        remote_config_sha = None
        if remote is not None:
            try:
                reply = self.ssh(ip, f"sha256sum {REMOTE_DOC3_CONFIG}", timeout=UP_TIMEOUT_S)
                if reply.returncode == 0:
                    parts = reply.stdout.strip().split()
                    candidate = parts[0].lower() if parts else ""
                    if re.fullmatch(r"[0-9a-f]{64}", candidate):
                        remote_config_sha = candidate
            except Exception:
                remote_config_sha = None
            if remote_config_sha is None:
                diffs.append("doc3.config_unverified")
        if local is not None and remote is not None:
            for ident in EXTRA_CORPUS_IDS:
                local_entries = local.get(ident) or []
                remote_entries = remote.get(ident) or []
                if len(local_entries) != 1 or len(remote_entries) != 1:
                    diffs.append(f"{ident}.entries")
                    continue
                left, right = local_entries[0], remote_entries[0]
                if left.get("commit") != right.get("commit"):
                    diffs.append(f"{ident}.commit")
                if left.get("mode") != right.get("mode"):
                    diffs.append(f"{ident}.mode")
                if left.get("mode") == "diff" or right.get("mode") == "diff":
                    if left.get("diff_base_ref") != right.get("diff_base_ref"):
                        diffs.append(f"{ident}.diff_base_ref")
                    if left.get("diff_base_sha") != right.get("diff_base_sha"):
                        diffs.append(f"{ident}.diff_base_sha")
                if bool(left.get("config")) != bool(right.get("config")):
                    diffs.append(f"{ident}.override")
        elif local is not None or remote is not None:
            source = local if local is not None else remote
            for ident in EXTRA_CORPUS_IDS:
                if len(source.get(ident) or []) != 1:
                    diffs.append(f"{ident}.entries")
        if remote is not None:
            for ident in EXTRA_CORPUS_IDS:
                entries = remote.get(ident) or []
                if len(entries) != 1:
                    continue
                entry = entries[0]
                if entry.get("source_repo") != REMOTE_SOURCE_LAYOUT[ident]:
                    diffs.append(f"{ident}.source_repo")
                if (entry.get("config") or None) != REMOTE_CONFIG_LAYOUT.get(ident):
                    diffs.append(f"{ident}.config")
        if local_config_sha is not None and remote_config_sha is not None \
                and local_config_sha != remote_config_sha:
            diffs.append("doc3.config_sha256")
        return list(dict.fromkeys(diffs))

    def _guard(self, phase: str) -> None:
        """Past the budget the attempt is an error, never a slow success."""
        if self.deadline is not None and self.clock.monotonic() >= self.deadline:
            raise Failure("run_timeout", f"{phase}: past {RUN_TIMEOUT_S:.0f}s")

    def _remaining(self, cap: float) -> float:
        if self.deadline is None:
            return cap
        return max(1.0, min(cap, self.deadline - self.clock.monotonic()))

    def _wait(self, what: str, timeout_s: float, poll):
        deadline = self.clock.monotonic() + timeout_s
        while True:
            value = poll()
            if value is not None:
                return value
            if self.clock.monotonic() >= deadline:
                raise Failure(f"{what}_timeout", f"{timeout_s:.0f}s")
            self.clock.sleep(POLL_S)

    # ---------------------------------------------------------------- check

    def check(self, base: str, candidate: str, label: str) -> None:
        """Everything that can refuse the attempt, before any resource exists."""
        missing = self.settings.missing()
        if missing:
            raise Failure(f"missing {missing[0]}", f"set {', '.join(missing)}")
        if not os.path.isfile(self.settings.ssh_key):
            raise Failure("missing PERF_GATE_SSH_KEY", self.settings.ssh_key)
        if not TAG_RE.fullmatch(base or ""):
            raise Failure("input_invalid", f"base {base!r}: a vX.Y.Z release tag")
        if not SHA_RE.fullmatch(candidate or ""):
            raise Failure("input_invalid", f"candidate {candidate!r}: a full 40-hex commit SHA")
        if not LABEL_RE.fullmatch(label or ""):
            raise Failure("input_invalid", f"label {label!r}: letters, digits, `.`, `_`, `-`")
        if os.path.exists(self.attempt_dir(label)):
            raise Failure("input_invalid", f"{self.attempt_dir(label)} exists; pass a new --label")
        # A release branch is measured before its merge, so any commit reachable
        # from an origin ref is a valid candidate, not only origin/develop.
        # Prune stale remote-tracking refs and stay non-interactive: a failed or
        # hanging fetch must refuse the attempt before any resource exists.
        try:
            fetch = self.fetch_origin()
        except subprocess.TimeoutExpired:
            raise Failure("fetch_failed", f"candidate {candidate!r}: git fetch origin timed out") from None
        if fetch.returncode != 0:
            detail = self.settings.scrub((fetch.stderr or "").strip())[:400]
            raise Failure("fetch_failed", f"candidate {candidate!r}: git fetch origin failed: {detail}")
        if self.git(["rev-parse", "--verify", f"refs/tags/{base}^{{commit}}"]).returncode != 0:
            raise Failure("input_invalid", f"base {base!r}: no such tag, fetch it first")
        if self.git(["rev-parse", "--verify", f"{candidate}^{{commit}}"]).returncode != 0:
            raise Failure("input_invalid", f"candidate {candidate!r}: unknown commit")
        reachable = bool(self.git(["for-each-ref", "--contains", candidate,
                                   "refs/remotes/origin"]).stdout.strip())
        tagged = bool(self.git(["tag", "--points-at", candidate]).stdout.strip())
        if not (reachable or tagged):
            raise Failure("input_invalid", f"candidate {candidate!r}: not reachable from origin refs and not tagged")

    # ------------------------------------------------------------------- up

    def resource_names(self, run: str, attempt: str) -> tuple[str, str]:
        return f"perf-gate-{run}-{attempt}-vm", f"perf-gate-{run}-{attempt}-vol"

    def up(self, label: str, run: str | None = None, attempt: str = "1") -> None:
        self._guard("up")
        missing = self.settings.missing()
        if missing:
            raise Failure(f"missing {missing[0]}", f"set {', '.join(missing)}")
        self._open(label)
        if (self.state.get("server") or {}).get("id") or (self.state.get("volume") or {}).get("id"):
            raise Failure("state_exists", f"{self.state_path} already records a pair; "
                                          f"`vm.py down --label {label}` first")
        # A leftover that could not be removed may still be a paid machine; a
        # second pair would make two, so the attempt stops instead of adding one.
        if self.sweep() != 0:
            raise Failure("sweep_failed", "a leftover was not removed; run `vm.py sweep` "
                                          "or delete it by id, then retry")
        run = run or self.settings.value("PERF_GATE_RUN") or time.strftime("%Y%m%dT%H%M%S", time.gmtime())
        vm_name, vol_name = self.resource_names(run, attempt)
        os.makedirs(self.out_dir, exist_ok=True)
        self.state.update({"label": label, "run": run, "attempt": attempt,
                           "started_at": iso_utc(self.clock.wall())})
        if self.settings.image_3c:
            self.state["cloud_extras"] = True
        else:
            self.state.pop("cloud_extras", None)
        self._write_state()

        volume = self.cloud.create_volume(vol_name)
        self.state["volume"] = {"id": volume["id"], "name": vol_name, "status": volume.get("status")}
        self._write_state()
        print(f"volume={volume['id']} name={vol_name} status={self.state['volume']['status']}")

        volume = self._wait("volume", UP_TIMEOUT_S, lambda: self._volume_available(volume["id"]))
        self.state["volume"]["status"] = volume.get("status")
        self._write_state()

        server = self.cloud.create_server(vm_name, volume["id"])
        self.state["server"] = {"id": server["id"], "name": vm_name, "status": "BUILD"}
        self._write_state()
        print(f"server={server['id']} name={vm_name} status=BUILD")

        server = self._wait("server", UP_TIMEOUT_S, lambda: self._server_active(server["id"]))
        ip = server_ip(server)
        if not ip:
            raise Failure("server_no_ip", server["id"])
        self.state["server"].update({"status": server.get("status"), "ip": ip})
        self._write_state()
        print(f"server={server['id']} status={server.get('status')} ip={ip}")

        self._verify_platform()
        self._wait("ssh", SSH_TIMEOUT_S, lambda: True if self.ssh(ip, "true").returncode == 0 else None)
        print(f"ssh=ok ip={ip}")

    def _volume_available(self, volume_id: str):
        reply = self.cloud.call("volume", "GET", f"/volumes/{volume_id}")
        volume = (reply.body or {}).get("volume") or {}
        status = volume.get("status")
        if status == "available":
            return volume
        if status == "error":
            raise Failure("volume_error", f"{volume_id}: {message(reply)}")
        return None

    def _server_active(self, server_id: str):
        reply = self.cloud.call("compute", "GET", f"/servers/{server_id}")
        server = (reply.body or {}).get("server") or {}
        status = server.get("status")
        if status == "ACTIVE":
            return server
        if status == "ERROR":
            raise Failure("server_error", f"{server_id}: {message(reply)}")
        return None

    def _verify_platform(self) -> None:
        """The record is only comparable on the named platform (И2)."""
        flavor_id = self.settings.value("PERF_GATE_FLAVOR_ID")
        reply = self.cloud.call("compute", "GET", f"/flavors/{flavor_id}")
        flavor = (reply.body or {}).get("flavor") or {}
        name = flavor.get("name")
        if name != FLAVOR_NAME:
            raise Failure("flavor_mismatch", f"{flavor_id}: {name!r}, expected {FLAVOR_NAME!r}")
        self.state["platform"] = {"flavor": {"id": flavor_id, "name": name,
                                             "vcpus": flavor.get("vcpus"), "ram": flavor.get("ram")}}
        image_id = self.settings.value("PERF_GATE_IMAGE_ID")
        expected_name = self.settings.image_name
        # Nova proxies images, so the controller still talks only to the three
        # cloud endpoints; where the proxy is gone the image id is the only
        # evidence and it is printed as unverified rather than assumed.
        reply = self.cloud.call("compute", "GET", f"/images/{image_id}")
        image = (reply.body or {}).get("image") or (reply.body if reply.status == 200 else {})
        image_name = (image or {}).get("name")
        if reply.status == 200 and image_name:
            if image_name != expected_name:
                raise Failure("image_mismatch", f"{image_id}: {image_name!r}, expected {expected_name!r}")
            self.state["platform"]["image"] = {"id": image_id, "name": image_name}
        else:
            self.state["platform"]["image"] = {"id": image_id, "name": "unverified"}
            print(f"image={image_id} name=unverified http={reply.status}")
        self._write_state()

    # ----------------------------------------------------------------- sync

    def sync(self, base: str, candidate: str, label: str) -> None:
        self._guard("sync")
        state = self._load(label)
        ip = state["server"]["ip"]
        harness_sha = self.git(["rev-parse", "HEAD"]).stdout.strip()
        digests = {name: sha256_dir(os.path.join(SCRIPTS, name)) for name in HARNESS_DIRS}

        remote = self.ssh(ip, f"test -d {REMOTE_SRC} && echo yes || echo no")
        clone_created = remote.stdout.strip() != "yes"
        if clone_created:
            origin = self.git(["remote", "get-url", "origin"]).stdout.strip()
            if not origin:
                raise Failure("sync_failed", "no origin remote to clone the harness from")
            reply = self.ssh(ip, f"mkdir -p {os.path.dirname(REMOTE_SRC)}")
            if reply.returncode != 0:
                raise Failure("sync_failed", f"mkdir: {reply.stderr.strip()[:400]}")
            reply = self.ssh(ip, f"git clone --no-checkout {origin} {REMOTE_SRC}")
            if reply.returncode != 0:
                raise Failure("sync_failed", f"clone: {reply.stderr.strip()[:400]}")

        reply = self.ssh(ip, f"mkdir -p {REMOTE_SRC}/scripts")
        if reply.returncode != 0:
            raise Failure("sync_failed", f"mkdir scripts: {reply.stderr.strip()[:400]}")

        for name in HARNESS_DIRS:
            reply = self.rsync(os.path.join(SCRIPTS, name) + "/",
                               f"{VM_USER}@{ip}:{REMOTE_SRC}/scripts/{name}/", ["--delete"])
            if reply.returncode != 0:
                raise Failure("sync_failed", f"rsync {name}: {reply.stderr.strip()[:400]}")

        reply = self.ssh(ip, f"git -C {REMOTE_SRC} fetch origin {base} {candidate}")
        if reply.returncode != 0:
            raise Failure("sync_failed", f"fetch: {reply.stderr.strip()[:400]}")

        reply = self.ssh(ip, f"mkdir -p {REMOTE_DATA}/tmp")
        if reply.returncode != 0:
            raise Failure("sync_failed", f"mkdir: {reply.stderr.strip()[:400]}")

        source = os.path.join(SCRIPTS, "perf-nightly", BASELINE_NAME)
        if os.path.isfile(source):
            reply = self.rsync(source, f"{VM_USER}@{ip}:{REMOTE_DATA}/{BASELINE_NAME}")
            if reply.returncode != 0:
                raise Failure("sync_failed", f"rsync {BASELINE_NAME}: {reply.stderr.strip()[:400]}")
            print(f"{BASELINE_NAME}=present")
        else:
            print(f"{BASELINE_NAME}=absent")

        reply = self.ssh(ip, f"cp {REMOTE_CORPORA} {REMOTE_DATA}/corpora.toml")
        if reply.returncode != 0:
            raise Failure("sync_failed", f"corpora: {reply.stderr.strip()[:400]}")

        if state.get("cloud_extras") is True:
            diffs = self._corpora_diff(ip)
            self.state["corpora_diff"] = diffs
            print(f"corpora_diff={json.dumps(diffs, ensure_ascii=False)}")

        self.state.update({"harness_sha": harness_sha, "harness_sha256": digests,
                           "clone_created": clone_created, "base": base, "candidate": candidate})
        self._write_state()
        print(f"harness_sha={harness_sha} clone_created={'yes' if clone_created else 'no'}")
        for name in HARNESS_DIRS:
            print(f"sha256_{name.replace('-', '_')}={digests[name]}")

    # ----------------------------------------------------------------- warm

    def warm(self, label: str) -> None:
        """Read every tracked ERP file twice: the page cache must be hot for the gate.

        A cold series on Ceph is not comparable to a warmed one.
        """
        self._guard("warm")
        state = self._load(label)
        ip = state["server"]["ip"]
        command = f"cd {REMOTE_ERP} && git ls-files -z | xargs -0 -n 64 cat > /dev/null"
        times = []
        for _ in range(2):
            started = self.clock.monotonic()
            reply = self.ssh(ip, command, timeout=UP_TIMEOUT_S)
            if reply.returncode != 0:
                raise Failure("warm_failed", f"rc {reply.returncode}: {reply.stderr.strip()[:400]}")
            times.append(self.clock.monotonic() - started)
        self.state["warm_s"] = [round(value, 3) for value in times]
        self._write_state()
        print(f"warm=ok pass1_s={times[0]:.1f} pass2_s={times[1]:.1f}")

    # ----------------------------------------------------------------- gate

    def gate(self, base: str, candidate: str, label: str) -> int:
        self._guard("gate")
        state = self._load(label)
        ip = state["server"]["ip"]
        command = gate_command(base, candidate, label, bool(state.get("cloud_extras")))
        try:
            reply = self.ssh(ip, command, timeout=self._remaining(GATE_TIMEOUT_S))
        except subprocess.TimeoutExpired:
            raise Failure("gate_timeout", f"{GATE_TIMEOUT_S:.0f}s") from None
        self.state.setdefault("gate", {}).update({"code": reply.returncode,
                                                  "finished_at": iso_utc(self.clock.wall())})
        self._write_state()
        print(f"gate=rc{reply.returncode}")
        return reply.returncode

    # ---------------------------------------------------------------- fetch

    def fetch(self, label: str, code: int) -> None:
        """Copy the pair back. Only code 0 with `pass` counts as success."""
        self._guard("fetch")
        state = self._load(label)
        ip = state["server"]["ip"]
        os.makedirs(self.out_dir, exist_ok=True)
        for name in ("summary.json", "report.md"):
            reply = self.rsync(f"{VM_USER}@{ip}:{REMOTE_DATA}/gates/{label}/{name}",
                               os.path.join(self.out_dir, name))
            if reply.returncode != 0 or not os.path.isfile(os.path.join(self.out_dir, name)):
                raise Failure("pair_missing", f"{name}: rc {reply.returncode}")
        summary = read_json(os.path.join(self.out_dir, "summary.json"))
        verdict = summary.get("verdict")
        if code == 0 and verdict != "pass":
            raise Failure("pair_verdict", f"code 0 but verdict {verdict!r}")
        payload = {"schema": RUN_SCHEMA, "label": label, "code": code, "verdict": verdict,
                   "harness_sha": state.get("harness_sha"), "harness_sha256": state.get("harness_sha256"),
                   "base": {"label": state.get("base"),
                            "sha": (summary.get("base") or {}).get("sha")},
                   "candidate": {"label": state.get("candidate"),
                                 "sha": (summary.get("candidate") or {}).get("sha")},
                   "volume": (state.get("volume") or {}).get("id"),
                   "server": (state.get("server") or {}).get("id"),
                   "platform": state.get("platform"), "warm_s": state.get("warm_s"),
                   "fetched_at": iso_utc(self.clock.wall()),
                   "pair": {name: sha256_file(os.path.join(self.out_dir, name))
                            for name in ("summary.json", "report.md")}}
        self._write_run(payload)
        print(f"fetch=ok out={self.out_dir} summary={payload['pair']['summary.json'][:16]} "
              f"report={payload['pair']['report.md'][:16]}")

    # ------------------------------------------------------------------ down

    def down(self, label: str | None = None, state_path: str | None = None) -> int:
        """Delete both resources and prove it with a 404 on each."""
        if not label and not state_path:
            raise Failure("no_state", "pass --label or --state")
        self._open(label or "", state_path)
        gone = {}
        try:
            server = self.state.get("server") or {}
            if server.get("id"):
                gone["server"] = self._delete_gone("compute", f"/servers/{server['id']}", DOWN_TIMEOUT_S)
            else:
                gone["server"] = "none"
            volume = self.state.get("volume") or {}
            if volume.get("id"):
                gone["volume"] = self._delete_gone("volume", f"/volumes/{volume['id']}", DOWN_TIMEOUT_S)
            else:
                gone["volume"] = "none"
        except Failure as exc:
            print(f"down=error reason={self.settings.scrub(str(exc))}")
            return 1
        for key in ("server", "volume"):
            print(f"{key}={gone[key]}")
        ok = all(value in ("gone", "none") for value in gone.values())
        print(f"down={'gone' if ok else 'left'}")
        self.state["down"] = {"server": gone["server"], "volume": gone["volume"],
                              "at": iso_utc(self.clock.wall())}
        if self.out_dir and os.path.isdir(self.out_dir):
            self._write_state()
        return 0 if ok else 1

    def _delete_gone(self, service: str, path: str, timeout_s: float) -> str:
        reply = self.cloud.call(service, "DELETE", path)
        if reply.status not in (200, 202, 204, 404):
            print(f"delete_http={reply.status} path={path}")
        try:
            self._wait(f"delete_{service}", timeout_s, lambda: True if self._gone(service, path) else None)
        except Failure:
            return f"left {path.rsplit('/', 1)[-1]}"
        return "gone"

    def _gone(self, service: str, path: str) -> bool:
        reply = self.cloud.call(service, "GET", path)
        return reply.status == 404

    # ---------------------------------------------------------------- status

    def status(self, label: str | None = None, state_path: str | None = None) -> int:
        if not label and not state_path:
            raise Failure("no_state", "pass --label or --state")
        self._open(label or "", state_path)
        left = 0
        found = 0
        for service, key, collection in (("compute", "server", "/servers"), ("volume", "volume", "/volumes")):
            entry = self.state.get(key) or {}
            if entry.get("id"):
                found += 1
                reply = self.cloud.call(service, "GET", f"{collection}/{entry['id']}")
                if reply.status == 404:
                    print(f"{key}=gone id={entry['id']}")
                    continue
                status = ((reply.body or {}).get(key) or {}).get("status")
                print(f"{key}={status} id={entry['id']}")
                left += 1
        if found:
            return 0
        # No state: name-based listing is the only way to see a leftover.
        for service, collection in (("compute", "/servers"), ("volume", "/volumes")):
            reply = self.cloud.call(service, "GET", collection)
            items = (reply.body or {}).get(collection.strip("/")) or []
            for item in items:
                if _sweep_family(item.get("name") or ""):
                    print(f"left {item.get('name')} id={item.get('id')}")
                    left += 1
        if not left:
            print("status=gone")
        return 0

    # ----------------------------------------------------------------- sweep

    def sweep(self) -> int:
        """Delete leftovers past their threshold; a leaked volume bills by the hour."""
        now = self.clock.wall()
        tally = {family: {"deleted": 0, "kept": 0, "failed": 0} for family in SWEEP_PREFIXES}
        for service, collection in (("compute", "/servers"), ("volume", "/volumes")):
            reply = self.cloud.call(service, "GET", collection)
            if reply.status != 200:
                print(f"sweep=failed service={service} http={reply.status}")
                return 1
            for item in (reply.body or {}).get(collection.strip("/")) or []:
                name = item.get("name") or ""
                family = _sweep_family(name)
                if family is None:
                    continue
                created = parse_iso(item.get("created_at") or "")
                age_h = (now - created) / 3600.0 if created is not None else 0.0
                if age_h < SWEEP_PREFIXES[family]:
                    tally[family]["kept"] += 1
                    continue
                reply = self.cloud.call(service, "DELETE", f"{collection}/{item.get('id')}")
                if reply.status in (200, 202, 204, 404):
                    tally[family]["deleted"] += 1
                    print(f"deleted {name} id={item.get('id')} age_h={age_h:.2f}")
                else:
                    tally[family]["failed"] += 1
                    print(f"sweep_failed {name} id={item.get('id')} http={reply.status}")
        for family, counts in tally.items():
            print(f"family={family} deleted={counts['deleted']} kept={counts['kept']} "
                  f"failed={counts['failed']}")
        total = {key: sum(c[key] for c in tally.values()) for key in ("deleted", "kept", "failed")}
        print(f"sweep=ok deleted={total['deleted']} kept={total['kept']} failed={total['failed']}")
        return 0 if total["failed"] == 0 else 1

    # ------------------------------------------------------------------- run

    def run(self, base: str, candidate: str, label: str, run: str | None = None,
            attempt: str = "1") -> int:
        os.makedirs(self.settings.data_dir, exist_ok=True)
        with open(os.path.join(self.settings.data_dir, ".lock"), "w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                print("preparation: vm_busy")
                return 3
            code = 3
            down_rc = 0
            self.deadline = self.clock.monotonic() + RUN_TIMEOUT_S
            try:
                self.check(base, candidate, label)
                self.up(label, run, attempt)
                self.sync(base, candidate, label)
                self.warm(label)
                code = self.gate(base, candidate, label)
                if code not in (0, 1, 2):
                    raise Failure("gate_failed", f"harness rc {code}")
                self.fetch(label, code)
            except Failure as exc:
                code = 3
                print(f"preparation: {self.settings.scrub(str(exc))}")
            except Exception as exc:  # an unexpected error must not exit as 1, which means `block`
                code = 3
                print(f"run=error reason={self.settings.scrub(f'{type(exc).__name__}: {exc}')}")
            finally:
                try:
                    down_rc = self.down(label)
                except Failure as exc:
                    print(f"down=error reason={self.settings.scrub(str(exc))}")
                    down_rc = 1
            if down_rc != 0:
                code = 3
            self._finalise_run(code, down_rc)
            outcome = {0: "pass", 1: "block", 2: "incomplete"}.get(code, "error")
            volume = (self.state.get("volume") or {}).get("id")
            server = (self.state.get("server") or {}).get("id")
            print(f"run={outcome} vm={server} volume={volume} out={self.out_dir} code={code}")
            return code


def _sweep_family(name: str) -> str | None:
    for prefix in SWEEP_PREFIXES:
        if name.startswith(prefix) and (name.endswith("-vm") or name.endswith("-vol")):
            return prefix
    return None


# ---------------------------------------------------------------------- cli


def _inputs(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--base", required=True, help="the release tag vX.Y.Z")
    parser.add_argument("--candidate", required=True, help="the full 40-hex candidate SHA")
    parser.add_argument("--label", required=True, help="results go to <DATA>/<label>/")


def parser() -> argparse.ArgumentParser:
    top = argparse.ArgumentParser(prog="vm.py", description=__doc__.splitlines()[0])
    sub = top.add_subparsers(dest="command", required=True)

    check = sub.add_parser("check", help="validate base, candidate and label before anything is created")
    _inputs(check)
    check.set_defaults(func=cmd_check)

    up = sub.add_parser("up", help="sweep, create the volume and the server, wait for SSH")
    up.add_argument("--label", required=True)
    up.add_argument("--run", help="resource name middle part (default: PERF_GATE_RUN or the UTC stamp)")
    up.add_argument("--attempt", default=os.environ.get("PERF_GATE_ATTEMPT", "1"))
    up.set_defaults(func=cmd_up)

    sync = sub.add_parser("sync", help="deliver the harness, the data files and the pinned objects")
    _inputs(sync)
    sync.set_defaults(func=cmd_sync)

    warm = sub.add_parser("warm", help="read every tracked ERP file twice to heat the page cache")
    warm.add_argument("--label", required=True)
    warm.set_defaults(func=cmd_warm)

    gate = sub.add_parser("gate", help="run perf_nightly.py gate over SSH in `env -i`")
    _inputs(gate)
    gate.set_defaults(func=cmd_gate)

    fetch = sub.add_parser("fetch", help="copy summary.json and report.md back and write run.json")
    fetch.add_argument("--label", required=True)
    fetch.add_argument("--code", type=int, default=0)
    fetch.set_defaults(func=cmd_fetch)

    down = sub.add_parser("down", help="delete the server and the volume, prove both with a 404")
    down.add_argument("--label")
    down.add_argument("--state", help="state.json of an attempt when --label is unknown")
    down.set_defaults(func=cmd_down)

    status = sub.add_parser("status", help="report both resources; with no state, list by name")
    status.add_argument("--label")
    status.add_argument("--state")
    status.set_defaults(func=cmd_status)

    sweep = sub.add_parser("sweep", help="delete perf-gate-* older than 6 h and perf-prep-* older than 18 h")
    sweep.set_defaults(func=cmd_sweep)

    run = sub.add_parser("run", help="check → sweep → up → sync → warm → gate → fetch → down")
    _inputs(run)
    run.add_argument("--run")
    run.add_argument("--attempt", default=os.environ.get("PERF_GATE_ATTEMPT", "1"))
    run.set_defaults(func=cmd_run)
    return top


def controller(settings: Settings) -> Controller:
    return Controller(settings)


def cmd_check(args, settings: Settings) -> int:
    controller(settings).check(args.base, args.candidate, args.label)
    print(f"check=ok base={args.base} candidate={args.candidate} label={args.label}")
    return 0


def cmd_up(args, settings: Settings) -> int:
    controller(settings).up(args.label, args.run, args.attempt)
    return 0


def cmd_sync(args, settings: Settings) -> int:
    controller(settings).sync(args.base, args.candidate, args.label)
    return 0


def cmd_warm(args, settings: Settings) -> int:
    controller(settings).warm(args.label)
    return 0


def cmd_gate(args, settings: Settings) -> int:
    return controller(settings).gate(args.base, args.candidate, args.label)


def cmd_fetch(args, settings: Settings) -> int:
    controller(settings).fetch(args.label, args.code)
    return 0


def cmd_down(args, settings: Settings) -> int:
    return controller(settings).down(args.label, args.state)


def cmd_status(args, settings: Settings) -> int:
    return controller(settings).status(args.label, args.state)


def cmd_sweep(args, settings: Settings) -> int:
    return controller(settings).sweep()


def cmd_run(args, settings: Settings) -> int:
    return controller(settings).run(args.base, args.candidate, args.label, args.run, args.attempt)


def main(argv=None) -> int:
    args = parser().parse_args(argv)
    settings = Settings()
    try:
        return args.func(args, settings)
    except Failure as exc:
        print(f"preparation: {settings.scrub(str(exc))}")
        return 3


if __name__ == "__main__":
    sys.exit(main())
