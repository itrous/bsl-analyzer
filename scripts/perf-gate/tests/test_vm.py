"""`vm.py` on a mock transport: names, orders, codes and cleanup.

Every test replaces `urlopen` with a bomb, so a test that reaches the network
fails instead of billing an hour of VM time.
"""

from __future__ import annotations

import ast
import contextlib
import fcntl
import io
import json
import os
import re
import shlex
import socket
import sys
import tempfile
import unittest
from unittest import mock

import fakes

import vm


def pair_writer(bench: fakes.Bench, verdict: str = "pass") -> None:
    """The far side of `rsync`: the pair the gate would have written."""

    def effect(argv):
        target = argv[-1]
        os.makedirs(os.path.dirname(target) or ".", exist_ok=True)
        if target.endswith("summary.json"):
            with open(target, "w", encoding="utf-8") as fh:
                json.dump({"verdict": verdict, "base": {"sha": fakes.BASE_SHA},
                           "candidate": {"sha": fakes.CANDIDATE}}, fh)
        else:
            with open(target, "w", encoding="utf-8") as fh:
                fh.write("# report\n")
        return ""

    bench.shell.on("gates/", effect=effect)


def quiet(func, *args, **kwargs):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        result = func(*args, **kwargs)
    return result, out.getvalue()


class Base(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = self._tmp.name
        self.bench = fakes.Bench(self.root)
        self._network = mock.patch.object(
            vm.urllib.request, "urlopen",
            side_effect=AssertionError("a test tried to reach the real network"))
        self._network.start()
        self.addCleanup(self._network.stop)

    def fresh(self) -> fakes.Bench:
        return fakes.Bench(tempfile.mkdtemp(dir=self.root))


class CheckTest(Base):
    def test_valid_inputs_touch_no_cloud(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(self.bench.http.log, [])

    def test_short_sha_is_refused_before_any_resource(self):
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE[:7], fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertIn("40-hex", ctx.exception.detail)
        self.assertEqual(self.bench.http.log, [])

    def test_tag_as_candidate_is_refused(self):
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.BASE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")

    def test_candidate_outside_origin_and_tags_is_refused(self):
        self.bench.shell.first("for-each-ref --contains", stdout="")
        self.bench.shell.first("tag --points-at", stdout="")
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertIn("origin", ctx.exception.detail)

    def test_candidate_reachable_from_origin_branch_is_accepted(self):
        self.bench.shell.first(
            "for-each-ref --contains",
            stdout=f"{fakes.CANDIDATE} commit\trefs/remotes/origin/pio/release-0-4-9\n")
        self.bench.shell.first("tag --points-at", stdout="")
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        calls = self.bench.shell.find("for-each-ref --contains")
        self.assertEqual(calls[0][-1], "refs/remotes/origin")
        self.assertTrue(self.bench.shell.find("fetch --quiet --prune origin"))

    def test_fetch_is_noninteractive_and_has_no_stdin(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        index = next(i for i, env in enumerate(self.bench.shell.envs) if env is not None)
        fetch_env = self.bench.shell.envs[index]
        self.assertEqual(fetch_env["GIT_TERMINAL_PROMPT"], "0")
        self.assertEqual(fetch_env["GIT_ASKPASS"], "/bin/false")
        self.assertEqual(fetch_env["SSH_ASKPASS"], "/bin/false")
        self.assertEqual(fetch_env["SSH_ASKPASS_REQUIRE"], "never")
        self.assertEqual(self.bench.shell.inputs[index], "")
        self.assertTrue(self.bench.shell.sessions[index])

    def test_fetch_preserves_configured_ssh_settings(self):
        for ssh_env in ({"GIT_SSH_COMMAND": "ssh -i /tmp/key",
                         "GIT_SSH": "/usr/local/bin/custom-ssh"},
                        {"GIT_SSH_COMMAND": ""}):
            with self.subTest(ssh_env=ssh_env):
                bench = self.fresh()
                with mock.patch.dict(os.environ, ssh_env):
                    bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
                fetch_env = next(env for env in bench.shell.envs if env is not None)
                for key, value in ssh_env.items():
                    self.assertEqual(fetch_env[key], value)

    def test_label_is_validated_before_fetch(self):
        self.bench.shell.first("fetch --quiet --prune origin", returncode=128, stderr="offline\n")
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, "../bad")
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertEqual(self.bench.shell.find("fetch"), [])

    def test_fetch_failure_is_named_with_its_reason(self):
        self.bench.shell.first("fetch --quiet --prune origin", returncode=128,
                               stderr="fatal: Could not read from remote repository.\n")
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "fetch_failed")
        self.assertIn("Could not read from remote repository", ctx.exception.detail)
        self.assertEqual(self.bench.http.log, [])

    def test_fetch_failure_masks_credentials_in_stderr(self):
        self.bench.shell.first(
            "fetch --quiet --prune origin", returncode=128,
            stderr="fatal: unable to access 'https://ci-token:S3CR3T@example.com/repo.git/': "
                   "The requested URL returned error: 403\n")
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "fetch_failed")
        self.assertNotIn("S3CR3T", str(ctx.exception))
        self.assertIn("***@example.com", ctx.exception.detail)

    def test_fetch_uses_explicit_heads_refspec(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        fetch = self.bench.shell.find("fetch --quiet --prune origin")[0]
        self.assertIn("+refs/heads/*:refs/remotes/origin/*", fetch)

    def test_base_tag_is_checked_after_fetch(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        calls = [" ".join(argv) for argv in self.bench.shell.commands]
        fetch = next(i for i, call in enumerate(calls) if "fetch --quiet --prune origin" in call)
        tag = next(i for i, call in enumerate(calls) if "rev-parse --verify refs/tags/" in call)
        self.assertLess(fetch, tag)

    def test_fetch_timeout_is_a_named_refusal(self):
        def timeout(argv):
            raise vm.subprocess.TimeoutExpired(argv, 120)

        self.bench.shell.first("fetch --quiet --prune origin", effect=timeout)
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "fetch_failed")
        self.assertIn("timed out", ctx.exception.detail)
        self.assertEqual(self.bench.http.log, [])

    def test_candidate_ancestor_of_develop_is_accepted(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)

    def test_unknown_candidate_is_refused(self):
        self.bench.shell.first(f"--verify {fakes.CANDIDATE}^{{commit}}", returncode=1)
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertIn("unknown commit", ctx.exception.detail)

    def test_uppercase_sha_is_the_same_candidate(self):
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE.upper(), fakes.LABEL)

    def test_tagged_candidate_is_accepted(self):
        self.bench.shell.first("for-each-ref --contains", stdout="")
        self.bench.shell.first("tag --points-at", stdout=fakes.BASE + "\n")
        self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)

    def test_base_must_be_a_release_tag(self):
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check("main", fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")

    def test_label_rules(self):
        for label in ("../x", "-leading-dash", "", "with space", "sla/sh"):
            with self.subTest(label=label):
                with self.assertRaises(vm.Failure) as ctx:
                    self.bench.make().check(fakes.BASE, fakes.CANDIDATE, label)
                self.assertEqual(ctx.exception.reason, "input_invalid")

    def test_used_label_is_refused(self):
        os.makedirs(os.path.join(self.bench.data_dir, fakes.LABEL))
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertIn("exists", ctx.exception.detail)
        self.assertEqual(self.bench.http.log, [])
        self.assertEqual(self.bench.shell.find("fetch"), [])

    def test_missing_base_tag_is_refused_before_up(self):
        self.bench.shell.first("rev-parse --verify refs/tags/", returncode=1)
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "input_invalid")
        self.assertIn("no such tag", ctx.exception.detail)
        self.assertEqual(self.bench.http.log, [])

    def test_missing_credential_refuses_before_up(self):
        env = dict(self.bench.env)
        env.pop("OS_PASSWORD")
        settings = vm.Settings(env)
        controller = vm.Controller(settings, http=self.bench.http, shell=self.bench.shell,
                                   clock=self.bench.clock)
        with self.assertRaises(vm.Failure) as ctx:
            controller.check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "missing OS_PASSWORD")
        self.assertEqual(self.bench.http.log, [])

    def test_missing_ssh_key_is_refused(self):
        env = dict(self.bench.env)
        env["PERF_GATE_SSH_KEY"] = os.path.join(self.root, "no-such-key")
        settings = vm.Settings(env)
        controller = vm.Controller(settings, http=self.bench.http, shell=self.bench.shell,
                                   clock=self.bench.clock)
        with self.assertRaises(vm.Failure) as ctx:
            controller.check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "missing PERF_GATE_SSH_KEY")


class CloudsYamlTest(unittest.TestCase):
    def test_os_cloud_resolves_the_os_variables(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "clouds.yaml")
            with open(path, "w", encoding="utf-8") as fh:
                fh.write("clouds:\n"
                         "  vkcloud:\n"
                         "    auth_url: https://auth.test/v3\n"
                         "    username: perf\n"
                         "    password: secret\n"
                         "    project_id: p1\n"
                         "    region_name: MS1\n"
                         "    user_domain_name: users\n"
                         "  other:\n"
                         "    auth_url: https://other.test/v3\n")
            settings = vm.Settings({"OS_CLOUD": "vkcloud", "OS_CLIENT_CONFIG_FILE": path})
            self.assertEqual(settings.value("OS_AUTH_URL"), "https://auth.test/v3")
            self.assertEqual(settings.value("OS_PROJECT_ID"), "p1")
            self.assertEqual(settings.value("OS_REGION_NAME"), "MS1")
            self.assertEqual(settings.value("OS_USER_DOMAIN_NAME"), "users")

    def test_nested_auth_section_and_quoted_hash(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "clouds.yaml")
            with open(path, "w", encoding="utf-8") as fh:
                # The shape `openstacksdk` writes: auth keys under `auth:`.
                fh.write("clouds:\n"
                         "  vkcloud:\n"
                         "    auth:\n"
                         "      auth_url: https://auth.test/v3\n"
                         "      username: perf\n"
                         "      password: \"pa#ss\"\n"
                         "      project_id: p1\n"
                         "      user_domain_name: users\n"
                         "    region_name: MS1   # comment starts after whitespace\n")
            settings = vm.Settings({"OS_CLOUD": "vkcloud", "OS_CLIENT_CONFIG_FILE": path})
            self.assertEqual(settings.value("OS_AUTH_URL"), "https://auth.test/v3")
            self.assertEqual(settings.value("OS_USERNAME"), "perf")
            self.assertEqual(settings.value("OS_PASSWORD"), "pa#ss")
            self.assertEqual(settings.value("OS_PROJECT_ID"), "p1")
            self.assertEqual(settings.value("OS_USER_DOMAIN_NAME"), "users")
            self.assertEqual(settings.value("OS_REGION_NAME"), "MS1")

    def test_unknown_cloud_gives_no_values(self):
        settings = vm.Settings({"OS_CLOUD": "nope",
                                "OS_CLIENT_CONFIG_FILE": os.path.join("/nonexistent", "clouds.yaml")})
        self.assertIn("OS_AUTH_URL", settings.missing())

    def test_secrets_are_masked_in_messages(self):
        settings = vm.Settings({"OS_PASSWORD": "hunter2"})
        self.assertEqual(settings.scrub("rc 401 password=hunter2"), "rc 401 password=***")
        self.assertEqual(settings.scrub("https://user:token@example.com/repo.git"),
                         "https://***@example.com/repo.git")
        self.assertEqual(settings.scrub("https://alice@corp.example:S3CR3T@git.example.com/repo.git"),
                         "https://***@git.example.com/repo.git")
        self.assertEqual(settings.scrub("https://example.com?contact=a@b"),
                         "https://example.com?contact=a@b")


class ShellTest(unittest.TestCase):
    def test_timeout_kills_the_process_group(self):
        with mock.patch.object(vm.os, "killpg", wraps=vm.os.killpg) as killpg:
            with self.assertRaises(vm.subprocess.TimeoutExpired):
                vm.Shell().run([sys.executable, "-c", "import time; time.sleep(30)"],
                               timeout=0.2, input="", start_new_session=True)
        killpg.assert_called_once()
        self.assertEqual(killpg.call_args[0][1], vm.signal.SIGKILL)

    def test_timeout_after_group_kill_does_not_wait_forever(self):
        process = mock.MagicMock()
        process.pid = 12345
        process.communicate.side_effect = [vm.subprocess.TimeoutExpired(["git"], 1),
                                           vm.subprocess.TimeoutExpired(["git"], 1)]
        process.__enter__.return_value = process
        with mock.patch.object(vm.subprocess, "Popen", return_value=process), \
                mock.patch.object(vm.os, "killpg"):
            with self.assertRaises(vm.subprocess.TimeoutExpired):
                vm.Shell().run(["git"], timeout=1, input="", start_new_session=True)
        calls = process.communicate.call_args_list
        self.assertEqual(calls[0], mock.call(input="", timeout=1))
        self.assertIn("timeout", calls[1].kwargs)

    def test_interrupt_kills_the_group_and_closes_the_process(self):
        process = mock.MagicMock()
        process.pid = 12345
        process.communicate.side_effect = KeyboardInterrupt
        process.__enter__.return_value = process
        with mock.patch.object(vm.subprocess, "Popen", return_value=process), \
                mock.patch.object(vm.os, "killpg") as killpg:
            with self.assertRaises(KeyboardInterrupt):
                vm.Shell().run(["git"], timeout=1, input="", start_new_session=True)
        killpg.assert_called_once_with(12345, vm.signal.SIGKILL)
        process.wait.assert_called_once()
        process.__exit__.assert_called_once()


class TransportTest(unittest.TestCase):
    def test_transport_failure_is_a_failed_call_not_an_exception(self):
        with mock.patch.object(vm.urllib.request, "urlopen", side_effect=OSError("network down")):
            http = vm.Http()
            reply = http.request("GET", "https://nova.test/v2.1/p/servers")
        self.assertEqual(reply.status, 0)
        self.assertIn("transport", reply.body["message"])
        self.assertEqual(http.hosts, ["nova.test"])


class UpTest(Base):
    def test_volume_first_then_server(self):
        controller = self.bench.make()
        with contextlib.redirect_stdout(io.StringIO()):
            controller.up(fakes.LABEL, "20112", "1")
        paths = self.bench.http.paths()
        self.assertIn(("GET", "/v2.1/proj0001/servers"), paths)
        self.assertLess(paths.index(("POST", "/v3/proj0001/volumes")),
                        paths.index(("POST", "/v2.1/proj0001/servers")))

        state = fakes.read_state(self.root)
        volume = self.bench.http.bodies("POST", "/volumes")[0]["volume"]
        self.assertEqual(volume["name"], "perf-gate-20112-1-vol")
        self.assertEqual(volume["volume_type"], "ceph-ssd")
        self.assertEqual(volume["size"], vm.VOLUME_SIZE_GB)
        self.assertEqual(volume["imageRef"], fakes.IMAGE_ID)
        self.assertEqual(volume["availability_zone"], "MS1")
        # Volume type inside `block_device_mapping_v2` needs Nova 2.67; the
        # volume is created on its own request instead.
        self.assertNotIn("block_device_mapping_v2", volume)

        server = self.bench.http.bodies("POST", "/servers")[0]["server"]
        self.assertEqual(server["name"], "perf-gate-20112-1-vm")
        self.assertEqual(server["flavorRef"], fakes.FLAVOR_ID)
        self.assertEqual(server["key_name"], "arch-itrous")
        self.assertEqual(server["networks"], [{"uuid": fakes.NETWORK_ID}])
        self.assertEqual(server["block_device_mapping_v2"],
                         [{"boot_index": 0, "uuid": state["volume"]["id"], "source_type": "volume",
                           "destination_type": "volume", "delete_on_termination": True}])

        self.assertTrue(state["volume"]["id"])
        self.assertTrue(state["server"]["id"])
        self.assertEqual(state["server"]["ip"], fakes.VM_IP)
        self.assertNotIn("adminPass", json.dumps(state))
        self.assertEqual(state["platform"]["flavor"]["name"], "STD3-16-32")
        self.assertEqual(state["platform"]["image"]["name"], "perf-gate-ubuntu24-20261213")

    def test_nova_microversion_header_only_on_nova(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.bench.make().up(fakes.LABEL, "20112", "1")
        for entry in self.bench.http.log:
            header = entry["headers"].get("X-OpenStack-Nova-API-Version")
            if "/v2.1/" in entry["path"]:
                self.assertEqual(header, "2.42", entry["path"])
            else:
                self.assertIsNone(header, entry["path"])

    def test_state_is_written_after_each_resource(self):
        snapshots: list[dict] = []
        real = vm.write_json

        def spy(path, payload):
            snapshots.append(json.loads(json.dumps(payload)))
            real(path, payload)

        with mock.patch.object(vm, "write_json", side_effect=spy):
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make().up(fakes.LABEL, "20112", "1")
        seen = [(bool(s.get("volume")), bool(s.get("server")),
                 bool((s.get("server") or {}).get("ip"))) for s in snapshots]
        self.assertIn((False, False, False), seen)
        self.assertIn((True, False, False), seen)
        self.assertIn((True, True, False), seen)
        self.assertIn((True, True, True), seen)

    def test_flavor_name_mismatch_aborts(self):
        self.bench.cloud.flavor = "STD3-16-32-OLD"
        with self.assertRaises(vm.Failure) as ctx:
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make().up(fakes.LABEL, "20112", "1")
        self.assertEqual(ctx.exception.reason, "flavor_mismatch")

    def test_image_name_mismatch_aborts(self):
        self.bench.cloud.image = "ubuntu-24.04-generic"
        with self.assertRaises(vm.Failure) as ctx:
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make().up(fakes.LABEL, "20112", "1")
        self.assertEqual(ctx.exception.reason, "image_mismatch")

    def test_image_proxy_absence_is_reported_not_assumed(self):
        self.bench.cloud.image_status = 404
        controller = self.bench.make()
        with contextlib.redirect_stdout(io.StringIO()):
            controller.up(fakes.LABEL, "20112", "1")
        self.assertEqual(fakes.read_state(self.root)["platform"]["image"]["name"], "unverified")

    def test_ssh_wait_polls_until_the_vm_answers(self):
        attempts = {"n": 0}

        def effect(argv):
            attempts["n"] += 1
            return (1, "") if attempts["n"] < 3 else (0, "")

        self.bench.shell.first("ubuntu@", effect=effect)
        with contextlib.redirect_stdout(io.StringIO()):
            self.bench.make().up(fakes.LABEL, "20112", "1")
        self.assertEqual(attempts["n"], 3)


class StateTest(Base):
    def _write_state(self, payload: str) -> None:
        directory = os.path.join(self.bench.data_dir, fakes.LABEL)
        os.makedirs(directory, exist_ok=True)
        with open(os.path.join(directory, "state.json"), "w", encoding="utf-8") as fh:
            fh.write(payload)

    def test_a_failed_write_keeps_the_previous_state(self):
        path = os.path.join(self.root, "state.json")
        vm.write_json(path, {"a": 1})
        with self.assertRaises(TypeError):
            vm.write_json(path, {"bad": {1, 2}})
        with open(path, encoding="utf-8") as fh:
            self.assertEqual(json.load(fh), {"a": 1})
        self.assertEqual([name for name in os.listdir(self.root) if ".tmp" in name], [])

    def test_corrupt_state_is_a_named_refusal(self):
        self._write_state("{")
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().status(fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "state_invalid")

    def test_state_without_an_address_refuses_by_name(self):
        self._write_state(json.dumps({"schema": 1, "server": {"id": "srv-1", "status": "BUILD"}}))
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().sync(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "no_ip")
        self.assertEqual(self.bench.http.log, [])

    def test_up_refuses_a_label_that_already_holds_a_pair(self):
        self.bench.up()
        servers = dict(self.bench.cloud.servers)
        with self.assertRaises(vm.Failure) as ctx:
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make().up(fakes.LABEL, "20113", "1")
        self.assertEqual(ctx.exception.reason, "state_exists")
        self.assertEqual(self.bench.cloud.servers, servers)


class DownTest(Base):
    def test_two_404_make_down_gone(self):
        controller = self.bench.up()
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("server=gone", out)
        self.assertIn("volume=gone", out)
        self.assertIn("down=gone", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_one_left_resource_fails_down(self):
        controller = self.bench.up()
        self.bench.http.routes.insert(
            0, ("GET", re.compile(re.escape("/v3/proj0001/volumes/vol-1") + "$"),
                lambda body, *groups: vm.Reply(200, {"volume": {"id": "vol-1", "status": "deleting"}})))
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 1)
        self.assertIn("volume=left", out)
        self.assertIn("down=left", out)

    def test_nothing_created_is_gone(self):
        controller = self.bench.make()
        os.makedirs(os.path.join(self.bench.data_dir, fakes.LABEL))
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("server=none", out)
        self.assertIn("volume=none", out)

    def test_dead_transport_reports_the_resource_as_left(self):
        controller = self.bench.up()
        volume_id = fakes.read_state(self.root)["volume"]["id"]
        self.bench.http.routes.insert(
            0, ("GET", re.compile(re.escape(f"/v3/proj0001/volumes/{volume_id}") + "$"),
                lambda body, *groups: vm.Reply(0, {"message": "transport: reset"})))
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 1)
        self.assertIn("volume=left", out)
        self.assertEqual(self.bench.cloud.servers, {})

    def test_expired_token_is_renewed_before_reporting_a_leftover(self):
        controller = self.bench.up()

        def intercept(entry):
            if entry["headers"].get("X-Auth-Token") == "expired":
                return vm.Reply(401, {"message": "token expired"})
            return None

        self.bench.http.intercept = intercept
        controller.cloud.token = "expired"
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("down=gone", out)
        self.assertEqual(controller.cloud.token, fakes.TOKEN)

    def test_auth_failure_during_down_is_reported(self):
        controller = self.bench.up()
        controller.cloud.token = None
        self.bench.http.routes.insert(
            0, ("POST", re.compile("/v3/auth/tokens$"),
                lambda body, *groups: vm.Reply(401, {"message": "denied"})))
        code, out = quiet(controller.down, fakes.LABEL)
        self.assertEqual(code, 1)
        self.assertIn("down=error", out)
        self.assertIn("auth_failed", out)

    def test_down_needs_a_target(self):
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make().down()
        self.assertEqual(ctx.exception.reason, "no_state")


class SweepTest(Base):
    def _seed(self):
        cloud = self.bench.cloud
        seeded = {
            "old_gate_vm": cloud.add_server("perf-gate-20112-1-vm", age_h=7),
            "young_gate_vm": cloud.add_server("perf-gate-20113-1-vm", age_h=5),
            "old_prep_vm": cloud.add_server("perf-prep-2026-12-12-vm", age_h=19),
            "young_prep_vm": cloud.add_server("perf-prep-2026-12-14-vm", age_h=17),
            "foreign_vm": cloud.add_server("my-own-vm", age_h=30),
            "old_gate_vol": cloud.add_volume("perf-gate-20112-1-vol", age_h=7),
            "young_gate_vol": cloud.add_volume("perf-gate-20113-1-vol", age_h=5),
            "old_prep_vol": cloud.add_volume("perf-prep-2026-12-12-vol", age_h=19),
            "young_prep_vol": cloud.add_volume("perf-prep-2026-12-14-vol", age_h=17),
            "foreign_vol": cloud.add_volume("my-own-vol", age_h=30),
        }
        return seeded

    def test_thresholds_take_name_and_age(self):
        seeded = self._seed()
        code, out = quiet(self.bench.make().sweep)
        self.assertEqual(code, 0)
        self.assertIn("deleted=4", out)
        self.assertIn("kept=4", out)
        self.assertIn("failed=0", out)
        self.assertIn("family=perf-gate- deleted=2 kept=2 failed=0", out)
        self.assertIn("family=perf-prep- deleted=2 kept=2 failed=0", out)
        for key in ("old_gate_vm", "old_prep_vm"):
            self.assertNotIn(seeded[key], self.bench.cloud.servers)
        for key in ("young_gate_vm", "young_prep_vm", "foreign_vm"):
            self.assertIn(seeded[key], self.bench.cloud.servers)
        for key in ("old_gate_vol", "old_prep_vol"):
            self.assertNotIn(seeded[key], self.bench.cloud.volumes)
        for key in ("young_gate_vol", "young_prep_vol", "foreign_vol"):
            self.assertIn(seeded[key], self.bench.cloud.volumes)

    def test_a_failed_sweep_stops_up_before_a_second_pair_exists(self):
        self.bench.cloud.add_server("perf-gate-old-1-vm", age_h=7)
        self.bench.http.routes.insert(
            0, ("DELETE", re.compile(r"^/v2\.1/proj0001/servers/"),
                lambda body, *groups: vm.Reply(500, {"message": "busy"})))
        with self.assertRaises(vm.Failure) as ctx:
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make().up(fakes.LABEL, "20112", "1")
        self.assertEqual(ctx.exception.reason, "sweep_failed")
        self.assertEqual(self.bench.http.bodies("POST", "/volumes"), [])
        self.assertEqual([s["name"] for s in self.bench.cloud.servers.values()],
                         ["perf-gate-old-1-vm"])

    def test_failed_delete_is_reported(self):
        self._seed()
        self.bench.http.routes.insert(
            0, ("DELETE", re.compile(r"^/v2\.1/proj0001/servers/"),
                lambda body, *groups: vm.Reply(500, {"message": "busy"})))
        code, out = quiet(self.bench.make().sweep)
        self.assertEqual(code, 1)
        self.assertIn("sweep_failed", out)
        self.assertIn("deleted=2", out)


class SyncTest(Base):
    def setUp(self):
        super().setUp()
        tree = os.path.join(self.root, "tree")
        for name in ("perf-nightly", "lsp-bench"):
            os.makedirs(os.path.join(tree, "scripts", name))
            with open(os.path.join(tree, "scripts", name, "mod.py"), "w", encoding="utf-8") as fh:
                fh.write(name)
        for name in ("gate-noise-vkcloud.json", "baseline-vkcloud.json"):
            with open(os.path.join(tree, "scripts", "perf-nightly", name), "w", encoding="utf-8") as fh:
                fh.write("{}")
        self.tree = tree
        for patcher in (mock.patch.object(vm, "SCRIPTS", os.path.join(tree, "scripts")),
                        mock.patch.object(vm, "REPO", tree)):
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_dirs_data_names_and_pins(self):
        controller = self.bench.up()
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        joined = self.bench.shell.joined()
        nightly = os.path.join(self.tree, "scripts", "perf-nightly")
        bench = os.path.join(self.tree, "scripts", "lsp-bench")
        remote_scripts = f"ubuntu@{fakes.VM_IP}:/opt/perf-gate/src/scripts"
        for source, name in ((nightly, "perf-nightly"), (bench, "lsp-bench")):
            calls = [call for call in self.bench.shell.commands
                     if call[0] == "rsync" and call[-2:] ==
                     [f"{source}/", f"{remote_scripts}/{name}/"]]
            self.assertEqual(len(calls), 1)
            self.assertIn("-a", calls[0])
            self.assertIn("--delete", calls[0])
        self.assertIn(f"git -C /opt/perf-gate/src fetch origin {fakes.BASE} {fakes.CANDIDATE}", joined)
        self.assertIn("cp /opt/perf-gate/corpora.toml /opt/perf-gate/data/corpora.toml", joined)
        self.assertNotIn("/opt/perf-gate/data/gate-noise.json", joined)
        self.assertIn(f"ubuntu@{fakes.VM_IP}:/opt/perf-gate/data/baseline-vkcloud.json", joined)
        self.assertIn(f"harness_sha={fakes.HARNESS_SHA}", out)
        self.assertIn("clone_created=no", out)
        state = fakes.read_state(self.root)
        self.assertEqual(state["harness_sha"], fakes.HARNESS_SHA)
        self.assertEqual(state["base"], fakes.BASE)

    def test_rsync_uses_same_ssh_security_and_identity_options(self):
        controller = self.bench.up()
        quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        ssh = self.bench.shell.find("StrictHostKeyChecking=accept-new")[0]
        rsyncs = [call for call in self.bench.shell.commands if call[0] == "rsync"]
        self.assertTrue(rsyncs)
        for call in rsyncs:
            transport = shlex.split(call[call.index("-e") + 1])
            self.assertEqual(transport, ssh[:-2])

    def test_fresh_clone_has_parents_before_rsync(self):
        self.bench.shell.first("test -d /opt/perf-gate/src", stdout="no\n")
        controller = self.bench.up()
        quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        calls = self.bench.shell.commands
        commands = [call[-1] for call in calls]
        parent = commands.index("mkdir -p /opt/perf-gate")
        clone = next(i for i, cmd in enumerate(commands) if cmd.startswith("git clone "))
        scripts = commands.index("mkdir -p /opt/perf-gate/src/scripts")
        rsync = next(i for i, call in enumerate(calls) if call[0] == "rsync")
        self.assertLess(parent, clone)
        self.assertLess(clone, scripts)
        self.assertLess(scripts, rsync)

    def test_warm_reads_from_corpus_root(self):
        controller = self.bench.up()
        quiet(controller.warm, fakes.LABEL)
        calls = self.bench.shell.find("ls-files -z")
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertTrue(call[-1].startswith(f"cd {vm.REMOTE_ERP} && "))

    def test_absent_baseline_is_named_not_invented(self):
        os.unlink(os.path.join(self.tree, "scripts", "perf-nightly", "baseline-vkcloud.json"))
        controller = self.bench.up()
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertIn("baseline-vkcloud.json=absent", out)
        self.assertNotIn("/opt/perf-gate/data/baseline-vkcloud.json", self.bench.shell.joined())

    def test_missing_clone_is_created(self):
        self.bench.shell.first("test -d /opt/perf-gate/src", stdout="no\n")
        controller = self.bench.up()
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertIn("git clone --no-checkout https://example.test/repo.git /opt/perf-gate/src",
                      self.bench.shell.joined())
        self.assertIn("clone_created=yes", out)


class GateTest(Base):
    def _command(self) -> str:
        calls = self.bench.shell.find("perf_nightly.py gate")
        self.assertEqual(len(calls), 1)
        return calls[0][-1]

    def test_clean_environment_and_arguments(self):
        controller = self.bench.up()
        quiet(controller.gate, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        command = self._command()
        words = command.split()
        self.assertEqual(words[:2], ["env", "-i"])
        allowlist = []
        for word in words[2:]:
            name = word.split("=", 1)[0]
            if "=" not in word or not re.fullmatch(r"[A-Z_]+", name):
                break
            allowlist.append(word)
        self.assertEqual(allowlist, [f"{name}={value}" for name, value in vm.gate_env().items()])
        self.assertNotIn("OS_", command)
        for leaked in (fakes.PASSWORD, fakes.TOKEN):
            self.assertNotIn(leaked, command)
        for expected in ("--data-dir /opt/perf-gate/data", f"--base {fakes.BASE}",
                         f"--candidate {fakes.CANDIDATE}", f"--label {fakes.LABEL}",
                         "--baseline /opt/perf-gate/data/baseline-vkcloud.json"):
            self.assertIn(expected, command)

    def test_harness_code_is_returned_as_is(self):
        controller = self.bench.up()
        self.bench.shell.first("perf_nightly.py gate", returncode=1)
        code, _ = quiet(controller.gate, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 1)
        self.assertEqual(fakes.read_state(self.root)["gate"]["code"], 1)


class RunTest(Base):
    def test_pass_copies_the_pair_and_deletes_both_resources(self):
        pair_writer(self.bench)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("run=pass", out)
        local = os.path.join(self.bench.data_dir, fakes.LABEL)
        with open(os.path.join(local, "run.json"), encoding="utf-8") as fh:
            run = json.load(fh)
        self.assertEqual(run["code"], 0)
        self.assertEqual(run["verdict"], "pass")
        self.assertEqual(run["harness_sha"], fakes.HARNESS_SHA)
        state = fakes.read_state(self.root)
        self.assertEqual(run["server"], state["server"]["id"])
        self.assertEqual(run["volume"], state["volume"]["id"])
        self.assertEqual(run["base"]["sha"], fakes.BASE_SHA)
        self.assertEqual(run["cleanup"], "gone")
        self.assertTrue(os.path.isfile(os.path.join(local, "summary.json")))
        self.assertTrue(os.path.isfile(os.path.join(local, "report.md")))
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        self.assertIn("down=gone", out)

    def test_block_and_incomplete_keep_the_pair(self):
        for rc, verdict, expected in ((1, "block", 1), (2, "incomplete", 2)):
            with self.subTest(code=rc):
                bench = self.fresh()
                bench.shell.first("perf_nightly.py gate", returncode=rc)
                pair_writer(bench, verdict)
                code, out = quiet(bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
                self.assertEqual(code, expected)
                self.assertIn(f"run={verdict}", out)
                local = os.path.join(bench.data_dir, fakes.LABEL)
                self.assertTrue(os.path.isfile(os.path.join(local, "summary.json")))
                self.assertTrue(os.path.isfile(os.path.join(local, "run.json")))
                self.assertEqual(bench.cloud.servers, {})
                self.assertEqual(bench.cloud.volumes, {})

    def test_transport_error_deletes_resources_and_skips_the_pair(self):
        self.bench.shell.first("perf_nightly.py gate", returncode=255)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("run=error", out)
        self.assertFalse(os.path.isfile(os.path.join(self.bench.data_dir, fakes.LABEL, "run.json")))
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_gate_timeout_is_an_error_not_a_block(self):
        def boom(argv):
            raise vm.subprocess.TimeoutExpired(argv, 1)

        self.bench.shell.first("perf_nightly.py gate", effect=boom)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("gate_timeout", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_unexpected_error_is_an_error_not_a_block(self):
        def boom(argv):
            raise OSError("rsync vanished")

        self.bench.shell.first("gates/", effect=boom)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("run=error", out)
        self.assertIn("OSError", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_pass_with_a_left_resource_is_not_success(self):
        pair_writer(self.bench)
        local = os.path.join(self.bench.data_dir, fakes.LABEL)

        def stubborn(body, *groups):
            # Available while the gate measures; after the pair is fetched it
            # refuses to disappear, which is what a stuck deletion looks like.
            status = "deleting" if os.path.isfile(os.path.join(local, "summary.json")) else "available"
            return vm.Reply(200, {"volume": {"id": "vol-1", "status": status}})

        self.bench.http.routes.insert(
            0, ("GET", re.compile(re.escape("/v3/proj0001/volumes/vol-1") + "$"), stubborn))
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("run=error", out)
        self.assertIn("volume=left", out)
        with open(os.path.join(local, "run.json"), encoding="utf-8") as fh:
            run = json.load(fh)
        self.assertEqual(run["code"], 3)
        self.assertEqual(run["cleanup"], "left")
        self.assertEqual(run["verdict"], "pass")

    def test_run_deadline_turns_into_an_error(self):
        pair_writer(self.bench)

        def slow(argv):
            self.bench.clock.t += vm.RUN_TIMEOUT_S + 1
            return ""

        self.bench.shell.first("perf_nightly.py gate", effect=slow)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("run_timeout", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_code_zero_without_pass_is_not_success(self):
        pair_writer(self.bench, "block")
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("pair_verdict", out)

    def test_a_failed_sweep_makes_run_an_error_without_a_pair(self):
        self.bench.cloud.add_server("perf-gate-old-1-vm", age_h=7)
        self.bench.http.routes.insert(
            0, ("DELETE", re.compile(r"^/v2\.1/proj0001/servers/"),
                lambda body, *groups: vm.Reply(500, {"message": "busy"})))
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("sweep_failed", out)
        self.assertFalse(os.path.isfile(os.path.join(self.bench.data_dir, fakes.LABEL, "run.json")))
        self.assertEqual(self.bench.http.bodies("POST", "/volumes"), [])
        self.assertEqual([s["name"] for s in self.bench.cloud.servers.values()],
                         ["perf-gate-old-1-vm"])

    def test_input_refusal_creates_nothing(self):
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE[:7], fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("preparation: input_invalid", out)
        self.assertEqual(self.bench.http.log, [])

    def test_two_runs_get_distinct_resource_ids(self):
        pair_writer(self.bench)
        pairs = []
        for label in ("pilot-1", "pilot-2"):
            code, _ = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, label)
            self.assertEqual(code, 0)
            with open(os.path.join(self.bench.data_dir, label, "run.json"), encoding="utf-8") as fh:
                run = json.load(fh)
            pairs.append((run["server"], run["volume"]))
        self.assertNotEqual(pairs[0], pairs[1])
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})

    def test_second_controller_gets_vm_busy(self):
        os.makedirs(self.bench.data_dir, exist_ok=True)
        with open(os.path.join(self.bench.data_dir, ".lock"), "w", encoding="utf-8") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("vm_busy", out)
        self.assertEqual(self.bench.http.log, [])


class StatusTest(Base):
    def test_state_resources_are_reported(self):
        controller = self.bench.up()
        code, out = quiet(controller.status, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("server=ACTIVE", out)
        self.assertIn("volume=available", out)

    def test_gone_resources_are_reported(self):
        controller = self.bench.up()
        self.bench.cloud.servers.clear()
        self.bench.cloud.volumes.clear()
        _, out = quiet(controller.status, fakes.LABEL)
        self.assertIn("server=gone", out)
        self.assertIn("volume=gone", out)

    def test_no_state_lists_by_name(self):
        self.bench.cloud.add_server("perf-gate-20112-1-vm", age_h=1)
        self.bench.cloud.add_server("unrelated", age_h=1)
        code, out = quiet(self.bench.make().status, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertIn("left perf-gate-20112-1-vm", out)
        self.assertNotIn("left unrelated", out)

    def test_empty_cloud_reports_gone(self):
        _, out = quiet(self.bench.make().status, fakes.LABEL)
        self.assertIn("status=gone", out)


class ContractTest(Base):
    def test_only_the_cloud_hosts_are_contacted(self):
        pair_writer(self.bench)
        code, _ = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertEqual(set(self.bench.http.hosts), {"auth.test", "nova.test", "cinder.test"})

    def test_sha256_dir_does_not_follow_links_or_block_on_special_files(self):
        with tempfile.TemporaryDirectory() as root:
            tree = os.path.join(root, "tree")
            os.makedirs(tree)
            with open(os.path.join(tree, "file.txt"), "w", encoding="utf-8") as fh:
                fh.write("regular")
            os.symlink("missing.json", os.path.join(tree, "dangling.json"))
            os.symlink("loop-b", os.path.join(tree, "loop-a"))
            os.symlink("loop-a", os.path.join(tree, "loop-b"))
            os.mkfifo(os.path.join(tree, "pipe"))
            digest = vm.sha256_dir(tree)
            self.assertRegex(digest, r"^[0-9a-f]{64}$")
            regular = os.path.join(root, "regular")
            os.makedirs(regular)
            with open(os.path.join(regular, "file.txt"), "w", encoding="utf-8") as fh:
                fh.write("regular")
            self.assertNotEqual(digest, vm.sha256_dir(regular))

    def test_no_gate_workflow_in_the_repository(self):
        workflows = os.path.join(vm.REPO, ".github", "workflows")
        if not os.path.isdir(workflows):
            return
        for name in sorted(os.listdir(workflows)):
            path = os.path.join(workflows, name)
            if not os.path.isfile(path):
                continue
            with open(path, encoding="utf-8") as fh:
                text = fh.read()
            self.assertNotIn("perf-gate", text, name)
            self.assertNotIn("perf_nightly", text, name)


class ProofTest(Base):
    def test_a_run_opens_no_socket_and_calls_no_urlopen(self):
        pair_writer(self.bench)
        urlopen = mock.Mock(side_effect=AssertionError("urlopen"))
        with mock.patch.object(vm.urllib.request, "urlopen", urlopen), \
                mock.patch.object(socket, "socket", side_effect=AssertionError("socket")):
            code, _ = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertEqual(urlopen.call_count, 0)

    def test_vm_imports_only_the_standard_library(self):
        with open(vm.__file__, encoding="utf-8") as fh:
            tree = ast.parse(fh.read())
        modules = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                modules.update(alias.name.split(".")[0] for alias in node.names)
            elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                modules.add(node.module.split(".")[0])
        self.assertIn("urllib", modules)
        self.assertEqual(sorted(modules - set(sys.stdlib_module_names)), [])

    def test_no_secret_reaches_the_console_or_the_artifacts(self):
        pair_writer(self.bench)
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 0)
        self.assertNotIn(fakes.PASSWORD, out)
        local = os.path.join(self.bench.data_dir, fakes.LABEL)
        for name in ("run.json", "state.json", "summary.json", "report.md"):
            with open(os.path.join(local, name), encoding="utf-8") as fh:
                text = fh.read()
            self.assertNotIn(fakes.PASSWORD, text, name)
            self.assertNotIn("admin-not-a-real-secret", text, name)

    def test_auth_error_with_a_secret_in_the_message_is_masked(self):
        def deny(body, *groups):
            return vm.Reply(401, {"message": f"bad password {fakes.PASSWORD}"})

        self.bench.http.routes.insert(0, ("POST", re.compile("/v3/auth/tokens$"), deny))
        code, out = quiet(self.bench.make().run, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(code, 3)
        self.assertIn("***", out)
        self.assertNotIn(fakes.PASSWORD, out)


class CliTest(unittest.TestCase):
    def test_help_lists_all_subcommands(self):
        out = io.StringIO()
        with self.assertRaises(SystemExit) as ctx, contextlib.redirect_stdout(out):
            vm.main(["--help"])
        self.assertEqual(ctx.exception.code, 0)
        for name in ("check", "up", "sync", "warm", "gate", "fetch", "down", "status", "sweep", "run"):
            self.assertIn(name, out.getvalue())

    def test_every_subcommand_has_its_own_help(self):
        for name in ("check", "up", "sync", "warm", "gate", "fetch", "down", "status", "sweep", "run"):
            with self.subTest(command=name):
                out = io.StringIO()
                with self.assertRaises(SystemExit) as ctx, contextlib.redirect_stdout(out):
                    vm.main([name, "--help"])
                self.assertEqual(ctx.exception.code, 0)
                self.assertIn("usage: vm.py", out.getvalue())


class ImageBinding3CTest(Base):
    """The second image pair is selected only by PERF_GATE_3C_IMAGE_ID."""

    def test_old_binding_keeps_the_old_id_name_and_no_mode_field(self):
        self.bench.cloud.image = "perf-gate-ubuntu24-20261213"
        controller = self.bench.make()
        with contextlib.redirect_stdout(io.StringIO()):
            controller.up(fakes.LABEL, "20112", "1")
        state = fakes.read_state(self.root)
        self.assertNotIn("cloud_extras", state)
        volume = self.bench.http.bodies("POST", "/volumes")[0]["volume"]
        self.assertEqual(volume["imageRef"], fakes.IMAGE_ID)
        self.assertEqual(state["platform"]["image"], {"id": fakes.IMAGE_ID,
                                                       "name": "perf-gate-ubuntu24-20261213"})

    def test_new_binding_uses_the_new_id_and_expects_the_new_name(self):
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        settings = self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        self.assertTrue(settings.image_3c)
        self.assertEqual(settings.image_name, fakes.IMAGE_NAME_3C)
        self.assertEqual(settings.value("PERF_GATE_IMAGE_ID"), fakes.IMAGE_ID_3C)
        controller = self.bench.make(settings)
        with contextlib.redirect_stdout(io.StringIO()):
            controller.up(fakes.LABEL, "20112", "1")
        volume = self.bench.http.bodies("POST", "/volumes")[0]["volume"]
        self.assertEqual(volume["imageRef"], fakes.IMAGE_ID_3C)
        state = fakes.read_state(self.root)
        self.assertTrue(state["cloud_extras"])
        self.assertEqual(state["platform"]["image"], {"id": fakes.IMAGE_ID_3C,
                                                       "name": fakes.IMAGE_NAME_3C})
        self.assertIn(("GET", f"/v2.1/proj0001/images/{fakes.IMAGE_ID_3C}"), self.bench.http.paths())

    def test_new_binding_refuses_a_foreign_image_name(self):
        self.bench.cloud.image = "other-image"
        settings = self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        with self.assertRaises(vm.Failure) as ctx:
            with contextlib.redirect_stdout(io.StringIO()):
                self.bench.make(settings).up(fakes.LABEL, "20112", "1")
        self.assertEqual(ctx.exception.reason, "image_mismatch")
        self.assertIn(fakes.IMAGE_NAME_3C, ctx.exception.detail)

    def test_new_binding_unverified_image_still_keeps_the_mode(self):
        self.bench.cloud.image_status = 404
        settings = self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        controller = self.bench.make(settings)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            controller.up(fakes.LABEL, "20112", "1")
        state = fakes.read_state(self.root)
        self.assertTrue(state["cloud_extras"])
        self.assertEqual(state["platform"]["image"], {"id": fakes.IMAGE_ID_3C, "name": "unverified"})
        self.assertIn("name=unverified", out.getvalue())

    def test_new_binding_replaces_the_old_id_without_needing_it_in_env(self):
        env = dict(self.bench.env)
        env.pop("PERF_GATE_IMAGE_ID", None)
        env["PERF_GATE_3C_IMAGE_ID"] = fakes.IMAGE_ID_3C
        settings = vm.Settings(env)
        self.assertEqual(settings.missing(), [])
        self.assertEqual(settings.value("PERF_GATE_IMAGE_ID"), fakes.IMAGE_ID_3C)
        self.assertEqual(settings.image_name, fakes.IMAGE_NAME_3C)

    def test_standalone_up_refuses_an_empty_new_binding_before_any_request(self):
        for value in ("", "   "):
            with self.subTest(value=value):
                bench = fakes.Bench(tempfile.mkdtemp(dir=self.root))
                bench.cloud.image_status = 404
                settings = bench.env_settings(PERF_GATE_3C_IMAGE_ID=value)
                with self.assertRaises(vm.Failure) as ctx:
                    with contextlib.redirect_stdout(io.StringIO()):
                        bench.make(settings).up(fakes.LABEL)
                self.assertEqual(ctx.exception.reason, "missing PERF_GATE_3C_IMAGE_ID")
                self.assertEqual(bench.http.log, [])
                self.assertEqual(bench.cloud.servers, {})
                self.assertEqual(bench.cloud.volumes, {})
                self.assertFalse(os.path.exists(fakes.state_path(bench.root)))

    def test_empty_new_binding_is_refused_before_any_resource(self):
        settings = self.bench.env_settings(PERF_GATE_3C_IMAGE_ID="")
        self.assertIsNone(settings.value("PERF_GATE_IMAGE_ID"))
        self.assertEqual(settings.missing(), ["PERF_GATE_3C_IMAGE_ID"])
        with self.assertRaises(vm.Failure) as ctx:
            self.bench.make(settings).check(fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        self.assertEqual(ctx.exception.reason, "missing PERF_GATE_3C_IMAGE_ID")
        self.assertEqual(self.bench.http.log, [])
        self.assertFalse(os.path.exists(fakes.state_path(self.root)))


class GateCommand3CTest(Base):
    """The gate mode is fixed by the attempt state, not by the later env."""

    def test_mode_follows_up_state_and_env_change_does_not_flip_it(self):
        bench = fakes.Bench(tempfile.mkdtemp(dir=self.root))
        bench.cloud.image = fakes.IMAGE_NAME_3C
        settings_new = bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        settings_old = bench.env_settings()
        with contextlib.redirect_stdout(io.StringIO()):
            bench.make(settings_new).up("new", "20112", "1")
        # Up happened with the new binding; a gate later seen with the old env
        # still carries the attempt's mode.
        with contextlib.redirect_stdout(io.StringIO()):
            bench.make(settings_old).gate(fakes.BASE, fakes.CANDIDATE, "new")
        commands = bench.shell.find("perf_nightly.py gate")
        self.assertEqual(len(commands), 1)
        self.assertTrue(commands[0][-1].endswith(" --cloud-extras"))
        # And the other way round: an old attempt gets no flag even if the env changes.
        bench.cloud.image = "perf-gate-ubuntu24-20261213"
        with contextlib.redirect_stdout(io.StringIO()):
            bench.make(settings_old).up("old", "20112", "2")
            bench.make(settings_new).gate(fakes.BASE, fakes.CANDIDATE, "old")
        commands = bench.shell.find("perf_nightly.py gate")
        self.assertEqual(len(commands), 2)
        self.assertNotIn("--cloud-extras", commands[1][-1])
        self.assertFalse(fakes.read_state(bench.root, "old").get("cloud_extras", False))

    def test_unverified_new_attempt_flags_the_gate(self):
        bench = fakes.Bench(tempfile.mkdtemp(dir=self.root))
        bench.cloud.image_status = 404
        settings_new = bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        with contextlib.redirect_stdout(io.StringIO()):
            bench.make(settings_new).up("u", "20112", "1")
            bench.make(bench.env_settings()).gate(fakes.BASE, fakes.CANDIDATE, "u")
        command = bench.shell.find("perf_nightly.py gate")[0][-1]
        self.assertTrue(command.endswith(" --cloud-extras"))
        words = command.split()
        self.assertIn("--baseline", words)
        self.assertEqual(words[words.index("--baseline") + 1], "/opt/perf-gate/data/baseline-vkcloud.json")


class CloudSyncCompareTest(SyncTest):
    """Inputs drift in sync: compare the home manifest/config with the image."""

    def setUp(self):
        super().setUp()
        self.home = os.path.join(self.root, "home")
        os.makedirs(self.home)
        self.enterContext(mock.patch.dict(os.environ, {"HOME": self.home}))
        self.doc3_text = '[source]\nroot = "src/cf"\n'
        config_path = fakes.local_config_path(self.home)
        self.erp_commit = "e" * 40
        self.doc3_commit = "1" * 40
        self.crm_commit = "2" * 40
        self.local = fakes.write_local_inputs(self.home, [
            {"id": "crm", "label": "local crm", "source_repo": os.path.join(self.home, "crm"),
             "commit": self.crm_commit, "mode": "full"},
            {"id": "erp", "label": "local erp", "source_repo": os.path.join(self.home, "erp"),
             "commit": self.erp_commit, "mode": "diff", "diff_base_ref": "vendor",
             "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "local doc3", "source_repo": os.path.join(self.home, "doc3"),
             "commit": self.doc3_commit, "mode": "full", "config": config_path},
            {"id": "ut", "label": "extra home", "source_repo": "/home/u/ut",
             "commit": "3" * 40, "mode": "full"},
        ], self.doc3_text)
        # A different platform path in the home manifest is not compared.
        with open(self.local["manifest"], encoding="utf-8") as fh:
            text = fh.read()
        with open(self.local["manifest"], "w", encoding="utf-8") as fh:
            fh.write(text.replace("/opt/perf-gate/help.json", "/home/u/help.json"))
        self.remote_entries = self.base_remote_entries()
        self.install_remote()

    def base_remote_entries(self):
        return [
            {"id": "erp", "label": "remote erp",
             "source_repo": "/opt/perf-gate/erp-at-9469321", "commit": self.erp_commit,
             "mode": "diff", "diff_base_ref": "vendor", "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "remote doc3", "source_repo": "/opt/perf-gate/doc3.git",
             "commit": self.doc3_commit, "mode": "full",
             "config": "/opt/perf-gate/configs/doc3.toml"},
            {"id": "crm", "label": "remote crm", "source_repo": "/opt/perf-gate/crm.git",
             "commit": self.crm_commit, "mode": "full"},
        ]

    def install_remote(self, manifest: str | None = None, sha: str | None = None, *,
                       manifest_rc: int = 0, manifest_stderr: str = "",
                       sha_rc: int = 0, sha_stderr: str = ""):
        manifest = fakes.toml_manifest(self.remote_entries) if manifest is None else manifest
        sha = self.local["sha256"] if sha is None else sha
        self.bench.shell.first("cat /opt/perf-gate/data/corpora.toml", stdout=manifest,
                               returncode=manifest_rc, stderr=manifest_stderr)
        self.bench.shell.first("sha256sum /opt/perf-gate/configs/doc3.toml",
                               stdout=f"{sha}  /opt/perf-gate/configs/doc3.toml\n",
                               returncode=sha_rc, stderr=sha_stderr)

    def up_extras(self, label: str = fakes.LABEL):
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        settings = self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C)
        controller = self.bench.make(settings)
        with contextlib.redirect_stdout(io.StringIO()):
            controller.up(label, "20112", "1")
        return controller

    def sync_extras(self, label: str = fakes.LABEL):
        controller = self.up_extras(label)
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, label)
        return controller, out, fakes.read_state(self.root, label)

    def test_matching_inputs_report_an_empty_list_and_do_not_print_manifests(self):
        self.install_remote(manifest_stderr="SECRET-STDERR-MARKER", sha_stderr="SECRET-SHA-STDERR")
        controller, out, state = self.sync_extras()
        self.assertEqual(state["corpora_diff"], [])
        self.assertIn("corpora_diff=[]", out)
        with open(fakes.state_path(self.root), encoding="utf-8") as fh:
            saved = fh.read()
        for marker in ("SECRET-STDERR-MARKER", "SECRET-SHA-STDERR", "local doc3", "remote doc3",
                       "/home/u/help.json"):
            self.assertNotIn(marker, out)
            self.assertNotIn(marker, saved)
        cat = self.bench.shell.find("cat /opt/perf-gate/data/corpora.toml")
        sha = self.bench.shell.find("sha256sum /opt/perf-gate/configs/doc3.toml")
        self.assertEqual(len(cat), 1)
        self.assertEqual(len(sha), 1)
        self.assertEqual(cat[0][-1], "cat /opt/perf-gate/data/corpora.toml")
        self.assertEqual(sha[0][-1], "sha256sum /opt/perf-gate/configs/doc3.toml")

    def test_differences_are_named_by_corpus_and_field(self):
        entries = [dict(entry) for entry in self.remote_entries]
        entries[0].update({"commit": "9" * 40, "diff_base_ref": "main", "diff_base_sha": "b" * 40})
        entries[1].update({"mode": "diff", "config": "/opt/perf-gate/configs/other.toml"})
        entries[2].update({"source_repo": "/opt/perf-gate/crm-old.git",
                           "config": "/opt/perf-gate/configs/crm.toml"})
        self.install_remote(manifest=fakes.toml_manifest(entries), sha="f" * 64)
        _, out, state = self.sync_extras()
        expected = {"erp.commit", "erp.diff_base_ref", "erp.diff_base_sha", "doc3.mode",
                    "doc3.config", "doc3.config_sha256", "crm.override", "crm.source_repo", "crm.config"}
        self.assertEqual(set(state["corpora_diff"]), expected)
        self.assertEqual(len(state["corpora_diff"]), len(expected))
        self.assertIn("corpora_diff=", out)
        self.assertIn("doc3.config_sha256", out)

    def test_missing_and_duplicate_entries_are_named(self):
        local_entries = [
            {"id": "erp", "label": "local erp", "source_repo": "/home/u/erp",
             "commit": self.erp_commit, "mode": "diff", "diff_base_ref": "vendor",
             "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "local doc3", "source_repo": "/home/u/doc3",
             "commit": self.doc3_commit, "mode": "full", "config": self.local["config"]},
        ]
        fakes.write_local_inputs(self.home, local_entries, self.doc3_text)
        _, _, state = self.sync_extras()
        self.assertEqual(state["corpora_diff"], ["crm.entries"])
        # Duplicate the ERP record in the remote manifest.
        entries = [dict(entry) for entry in self.remote_entries]
        entries.append(dict(entries[0]))
        fakes.write_local_inputs(self.home, [
            {"id": "erp", "label": "local erp", "source_repo": "/home/u/erp",
             "commit": self.erp_commit, "mode": "diff", "diff_base_ref": "vendor",
             "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "local doc3", "source_repo": "/home/u/doc3",
             "commit": self.doc3_commit, "mode": "full", "config": self.local["config"]},
            {"id": "crm", "label": "local crm", "source_repo": "/home/u/crm",
             "commit": self.crm_commit, "mode": "full"},
        ], self.doc3_text)
        self.install_remote(manifest=fakes.toml_manifest(entries))
        _, _, state = self.sync_extras("dup")
        self.assertEqual(state["corpora_diff"], ["erp.entries"])

    def test_a_missing_local_manifest_is_named_not_a_failure(self):
        os.unlink(self.local["manifest"])
        _, out, state = self.sync_extras("nolocal")
        self.assertEqual(state["corpora_diff"], ["local.unverified"])
        self.assertIn("local.unverified", out)

    def test_a_broken_remote_read_is_named_not_a_failure(self):
        self.bench.shell.first("cat /opt/perf-gate/data/corpora.toml", stdout="", returncode=1,
                               stderr="SECRET-REMOTE-ERR")
        _, out, state = self.sync_extras("noremote")
        self.assertEqual(state["corpora_diff"], ["remote.unverified"])
        self.assertNotIn("SECRET-REMOTE-ERR", out)

    def test_invalid_remote_toml_is_remote_unverified(self):
        self.bench.shell.first("cat /opt/perf-gate/data/corpora.toml", stdout="[broken\n",
                               returncode=0)
        _, _, state = self.sync_extras("badremote")
        self.assertEqual(state["corpora_diff"], ["remote.unverified"])

    def test_a_missing_local_doc3_config_is_named(self):
        os.unlink(self.local["config"])
        _, out, state = self.sync_extras("noconfig")
        self.assertEqual(state["corpora_diff"], ["doc3.config_unverified"])
        self.assertIn("doc3.config_unverified", out)

    def test_a_failed_remote_doc3_hash_is_named_without_stderr(self):
        self.bench.shell.first("sha256sum /opt/perf-gate/configs/doc3.toml", stdout="", returncode=1,
                               stderr="SECRET-SHA-ERR")
        _, out, state = self.sync_extras("nosha")
        self.assertEqual(state["corpora_diff"], ["doc3.config_unverified"])
        self.assertNotIn("SECRET-SHA-ERR", out)

    def test_a_failed_cp_stays_sync_failed_before_comparison(self):
        self.bench.shell.first("cp /opt/perf-gate/corpora.toml /opt/perf-gate/data/corpora.toml",
                               returncode=1, stderr="cp failed")
        controller = self.up_extras("cpfail")
        with self.assertRaises(vm.Failure) as ctx:
            quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, "cpfail")
        self.assertEqual(ctx.exception.reason, "sync_failed")
        self.assertFalse(self.bench.shell.find("cat /opt/perf-gate/data/corpora.toml"))

    def test_a_fifo_local_manifest_is_unverified_without_blocking(self):
        os.unlink(self.local["manifest"])
        os.mkfifo(self.local["manifest"])
        _, out, state = self.sync_extras("fifo-manifest")
        self.assertEqual(state["corpora_diff"], ["local.unverified"])
        self.assertIn("local.unverified", out)

    def test_a_fifo_local_doc3_config_or_link_to_it_is_unverified_without_blocking(self):
        config = self.local["config"]
        os.unlink(config)
        os.mkfifo(config)
        controller = self.up_extras("fifo-config")
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, "fifo-config")
        state = fakes.read_state(self.root, "fifo-config")
        self.assertEqual(state["corpora_diff"], ["doc3.config_unverified"])
        self.assertIn("doc3.config_unverified", out)
        fifo = os.path.join(self.home, "other.fifo")
        os.unlink(config)
        os.mkfifo(fifo)
        os.symlink(fifo, config)
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, "fifo-config")
        state = fakes.read_state(self.root, "fifo-config")
        self.assertEqual(state["corpora_diff"], ["doc3.config_unverified"])
        self.assertIn("doc3.config_unverified", out)

    def test_old_attempt_does_not_read_or_report_comparison_inputs(self):
        controller = self.bench.up()
        before = len(self.bench.shell.commands)
        _, out = quiet(controller.sync, fakes.BASE, fakes.CANDIDATE, fakes.LABEL)
        state = fakes.read_state(self.root)
        self.assertNotIn("corpora_diff", state)
        self.assertNotIn("corpora_diff", out)
        added = self.bench.shell.commands[before:]
        self.assertFalse(any("cat /opt/perf-gate/data/corpora.toml" in " ".join(argv) or
                             "sha256sum /opt/perf-gate/configs/doc3.toml" in " ".join(argv)
                             for argv in added))


class CloudExtrasRunTest(SyncTest):
    """Run the new and then the old pair: one pair per run, cleanup and codes."""

    def setUp(self):
        super().setUp()
        self.home = os.path.join(self.root, "home")
        os.makedirs(self.home)
        self.enterContext(mock.patch.dict(os.environ, {"HOME": self.home}))
        self.doc3_text = '[source]\nroot = "src/cf"\n'
        config = fakes.local_config_path(self.home)
        self.local = fakes.write_local_inputs(self.home, [
            {"id": "erp", "label": "erp", "source_repo": "/home/u/erp", "commit": "e" * 40,
             "mode": "diff", "diff_base_ref": "vendor", "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "doc3", "source_repo": "/home/u/doc3", "commit": "1" * 40,
             "mode": "full", "config": config},
            {"id": "crm", "label": "crm", "source_repo": "/home/u/crm", "commit": "2" * 40,
             "mode": "full"},
        ], self.doc3_text)
        remote = [
            {"id": "erp", "label": "erp", "source_repo": "/opt/perf-gate/erp-at-9469321",
             "commit": "e" * 40, "mode": "diff", "diff_base_ref": "vendor", "diff_base_sha": "a" * 40},
            {"id": "doc3", "label": "doc3", "source_repo": "/opt/perf-gate/doc3.git",
             "commit": "1" * 40, "mode": "full", "config": "/opt/perf-gate/configs/doc3.toml"},
            {"id": "crm", "label": "crm", "source_repo": "/opt/perf-gate/crm.git",
             "commit": "2" * 40, "mode": "full"},
        ]
        self.bench.shell.first("cat /opt/perf-gate/data/corpora.toml",
                               stdout=fakes.toml_manifest(remote))
        self.bench.shell.first("sha256sum /opt/perf-gate/configs/doc3.toml",
                               stdout=f"{self.local['sha256']}  /opt/perf-gate/configs/doc3.toml\n")

    def test_new_run_then_old_run_each_cleans_its_own_pair(self):
        pair_writer(self.bench)
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        new = self.bench.make(self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C))
        code, out = quiet(new.run, fakes.BASE, fakes.CANDIDATE, "new-1")
        self.assertEqual(code, 0)
        self.assertIn("run=pass", out)
        gate_cmd = self.bench.shell.find("perf_nightly.py gate")[0][-1]
        self.assertTrue(gate_cmd.endswith(" --cloud-extras"))
        state_new = fakes.read_state(self.root, "new-1")
        self.assertTrue(state_new["cloud_extras"])
        self.assertEqual(state_new["corpora_diff"], [])
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        with open(os.path.join(self.bench.data_dir, "new-1", "run.json"), encoding="utf-8") as fh:
            run_new = json.load(fh)
        self.assertEqual((run_new["code"], run_new["cleanup"]), (0, "gone"))

        # Back to the old pair in the next run: old ID/name, no flag, no comparison.
        self.bench.cloud.image = "perf-gate-ubuntu24-20261213"
        old = self.bench.make(self.bench.env_settings())
        code, out = quiet(old.run, fakes.BASE, fakes.CANDIDATE, "old-2")
        self.assertEqual(code, 0)
        self.assertIn("run=pass", out)
        commands = self.bench.shell.find("perf_nightly.py gate")
        self.assertEqual(len(commands), 2)
        self.assertNotIn("--cloud-extras", commands[1][-1])
        state_old = fakes.read_state(self.root, "old-2")
        self.assertNotIn("cloud_extras", state_old)
        self.assertNotIn("corpora_diff", state_old)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        volume_bodies = self.bench.http.bodies("POST", "/volumes")
        server_bodies = self.bench.http.bodies("POST", "/servers")
        self.assertEqual([body["volume"]["imageRef"] for body in volume_bodies],
                         [fakes.IMAGE_ID_3C, fakes.IMAGE_ID])
        self.assertEqual(len(volume_bodies), 2)
        self.assertEqual(len(server_bodies), 2)
        self.assertEqual(len(self.bench.shell.find("cat /opt/perf-gate/data/corpora.toml")), 1)

    def test_new_run_block_keeps_pair_and_cleanup_still_gone(self):
        pair_writer(self.bench, "block")
        self.bench.shell.first("perf_nightly.py gate", returncode=1)
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        controller = self.bench.make(self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C))
        code, out = quiet(controller.run, fakes.BASE, fakes.CANDIDATE, "new-block")
        self.assertEqual(code, 1)
        self.assertIn("run=block", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        with open(os.path.join(self.bench.data_dir, "new-block", "run.json"), encoding="utf-8") as fh:
            run = json.load(fh)
        self.assertEqual((run["code"], run["verdict"], run["cleanup"]), (1, "block", "gone"))
        self.assertTrue(os.path.isfile(os.path.join(self.bench.data_dir, "new-block", "summary.json")))

    def test_new_run_incomplete_is_code_two_and_cleans_up(self):
        pair_writer(self.bench, "incomplete")
        self.bench.shell.first("perf_nightly.py gate", returncode=2)
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        controller = self.bench.make(self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C))
        code, out = quiet(controller.run, fakes.BASE, fakes.CANDIDATE, "new-incomplete")
        self.assertEqual(code, 2)
        self.assertIn("run=incomplete", out)
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        with open(os.path.join(self.bench.data_dir, "new-incomplete", "run.json"), encoding="utf-8") as fh:
            run = json.load(fh)
        self.assertEqual((run["code"], run["verdict"], run["cleanup"]), (2, "incomplete", "gone"))
        self.assertTrue(self.bench.shell.find("perf_nightly.py gate")[0][-1].endswith(" --cloud-extras"))


class SpecialSmallDeliveryTest(SyncTest):
    """A broken delivered small record stays a gate incomplete, not host failure."""

    def setUp(self):
        super().setUp()
        home = os.path.join(self.root, "empty-home")
        os.makedirs(home, exist_ok=True)
        self.enterContext(mock.patch.dict(os.environ, {"HOME": home}))
        os.symlink("missing.json",
                   os.path.join(self.tree, "scripts", "perf-nightly", "baseline-vkcloud-doc3.json"))

    def test_a_dangling_small_record_link_is_delivered_not_rejected_by_host_hash(self):
        pair_writer(self.bench, "incomplete")
        self.bench.shell.first("perf_nightly.py gate", returncode=2)
        self.bench.cloud.image = fakes.IMAGE_NAME_3C
        controller = self.bench.make(self.bench.env_settings(PERF_GATE_3C_IMAGE_ID=fakes.IMAGE_ID_3C))
        code, out = quiet(controller.run, fakes.BASE, fakes.CANDIDATE, "dangling-row")
        self.assertEqual(code, 2)
        self.assertIn("run=incomplete", out)
        self.assertTrue(self.bench.shell.find("perf_nightly.py gate"))
        self.assertEqual(self.bench.cloud.servers, {})
        self.assertEqual(self.bench.cloud.volumes, {})
        with open(os.path.join(self.bench.data_dir, "dangling-row", "run.json"), encoding="utf-8") as fh:
            run = json.load(fh)
        self.assertEqual((run["code"], run["verdict"], run["cleanup"]), (2, "incomplete", "gone"))


if __name__ == "__main__":
    unittest.main()
