"""The release gate on a fake server (plan docs/plans/release-gate-graph-ready.md §7, §10, §11):
the protocol of one run, the order of the runs and what is done about a run
under foreign load, the answers and ceilings, the refusals, the controls, the
calibration and the report. The clock is virtual and the machine scripted
(`gate_fixtures.py`); nothing here waits for time."""

import contextlib
import fcntl
import io
import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

from helpers import FakeClock, mock_env, run_git, set_mode

import common
import gate
import perf_nightly
import procs
import scenarios
import verdict
from common import HarnessError, read_json, write_json
from gate_fixtures import BASE_SHA, BASE_TAG, CAND_LABEL, GateCase, MACHINE, ScriptedMachine, timed

# The release protocol as the ad-hoc driver of the measurement of 2026-10-29 ran it
# (/home/itrous/src/.temp/bsl304-plan-bench/driver3.py:28-30, :195-236).
S1 = "ОбщегоНазначения.ОбщийМодуль"
S2 = "ОбщегоНазначения.ЗначениеРеквизитаОбъекта"
MODULE = "src/cf/CommonModules/ОбщегоНазначения/Ext/Module.bsl"
EXTRA = ("ЗначениеРеквизитаОбъекта", "ЗначениеРеквизит", "ОбщегоНазначения")
STATUS = [("diagnostics", {"action": "status"}), ("graph", {"action": "status"})]
RESOLVE = [("symbol_info", {"symbol": S1}), ("graph", {"action": "resolve", "query": S1}),
           *[("graph", {"action": "resolve", "query": q, "top": 50}) for q in EXTRA]]
FAST_PATH = [
    ("metadata", {"action": "tree", "filter": "Справочник"}),
    ("metadata", {"action": "object", "object_type": "Подсистема", "object_name": "СтандартныеПодсистемы"}),
    ("graph", {"action": "neighbors", "id": "mdo/CommonModule/ОбщегоНазначения", "dir": "in",
               "edge_kinds": ["subsystem_membership"]}),
]
ANSWERS_A = ["c-graph-resolve", "c-graph-resolve-extra-0", "c-graph-resolve-extra-1", "c-graph-resolve-extra-2",
             "d-graph-resolve-3", "f-diagnostics-workspace"]
LIMIT_KB = 7168 * 1024


def read_bytes(path):
    with open(path, "rb") as fh:
        return fh.read()


def candidate_slower(factor, field="wall"):
    """Script value: the candidate takes `factor` times the base (100) in series A, rounds one and two apart."""
    return lambda run: 100.0 * factor if run.role == "c" and run.series == "A" else 100.0


class Protocol(GateCase):
    """One run of the gate repeats the calls and the pauses of the release protocol."""

    def test_series_a_follows_the_release_protocol(self):
        mock_env(self, {"BSL_MCP_BROKER": "1", "BSL_LOG": "debug"})
        record = self.one_run("A", "candidate")
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual([(t["name"], t["arguments"]) for t in self.tools()], [
            *STATUS, *RESOLVE, *FAST_PATH, ("diagnostics", {"action": "file", "path": MODULE}),
            ("symbol_info", {"symbol": S1}), ("symbol_info", {"symbol": S2}),
            ("graph", {"action": "resolve", "query": S1}), ("graph", {"action": "resolve", "query": S2}),
            ("diagnostics", {"action": "workspace", "max_files": 5000})])
        self.assertEqual(self.clock.sleeps, [5.0, 10.0, 5.0])
        [launch] = self.launches()
        self.assertEqual(launch["argv"], ["mcp", "serve", "--profile", "workspace", "--source-dir", self.erp])
        self.assertEqual(launch["cwd"], self.erp)
        self.assertNotIn("BSL_MCP_BROKER", launch["env"])
        self.assertNotIn("BSL_LOG", launch["env"])
        self.assertEqual(launch["env"]["BSL_CACHE_DIR"], os.path.join(self.run_dir, "cache"))
        self.assertEqual(launch["env"][procs.MARKER], record["run_id"])
        self.assertEqual(sorted(os.listdir(os.path.join(self.run_dir, "answers"))),
                         sorted(f"{name}.json" for name in ANSWERS_A))
        with open(os.path.join(self.run_dir, "answers", "c-graph-resolve.json"), "rb") as fh:
            canonical = fh.read()
        self.assertTrue(json.loads(canonical))
        self.assertEqual(canonical, json.dumps(json.loads(canonical), sort_keys=True, ensure_ascii=False).encode())
        saved = read_json(os.path.join(self.run_dir, "r.json"))
        self.assertEqual(saved, record)
        metrics = record["metrics"]
        self.assertEqual({k: metrics[k] for k in ("graph_ready_s", "graph_ready_cpu_s", "foreign_cores",
                                                   "graph_resolve_s", "metadata_tree_s", "metadata_subsystem_s",
                                                   "graph_neighbors_s", "diagnostics_workspace_s", "hwm_kb")},
                         {"graph_ready_s": 100.0, "graph_ready_cpu_s": 40.0, "foreign_cores": 0.0,
                          "graph_resolve_s": 17.8, "metadata_tree_s": 0.02, "metadata_subsystem_s": 0.03,
                          "graph_neighbors_s": 0.01, "diagnostics_workspace_s": 22.1, "hwm_kb": 4 << 20})
        for key in ("schema", "run_id", "binary", "errors", "held", "reason", "env_fingerprint", "k", "runs",
                    "controls", "load_before", "load_after"):
            self.assertIn(key, record)
        self.assertEqual((record["k"], record["runs"], record["controls"], record["reason"]), (1, 3, None, None))
        self.assertEqual(record["stop"]["final"]["left"], [])

    def test_series_b_adds_the_references_tool_and_runs_only_references(self):
        record = self.one_run("B", "candidate")
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual([(t["name"], t["arguments"]) for t in self.tools()], [
            *STATUS, ("references", {"symbol": S1}), ("references", {"symbol": S1}),
            ("references", {"symbol": S2})])
        [launch] = self.launches()
        self.assertEqual(launch["argv"], ["mcp", "serve", "--profile", "workspace", "--source-dir", self.erp,
                                          "--enable-tool", "references"])
        self.assertEqual(self.clock.sleeps, [5.0, 10.0])
        metrics = record["metrics"]
        self.assertEqual((metrics["references_1_s"], metrics["references_2_same_s"], metrics["references_3_other_s"]),
                         (56.5, 24.9, 50.3))
        self.assertNotIn("diagnostics_workspace_s", metrics)
        self.assertNotIn("graph_resolve_s", metrics)
        self.assertFalse(os.path.exists(os.path.join(self.run_dir, "answers")))

    def test_a_series_b_server_without_the_references_tool_is_not_held(self):
        set_mode("graph_answers", "sweep_answers")
        record = self.one_run("B", "candidate")
        self.assertEqual((record["held"], record["reason"]), (False, "tool_missing"))

    def test_an_answer_without_its_list_fails_the_run(self):
        set_mode("sweep_answers", "refs_tool")
        record = self.one_run("A")
        self.assertEqual((record["held"], record["reason"]), (False, "call_failed"))
        self.assertTrue(any("graph_resolve" in e and "candidates" in e for e in record["errors"]), record["errors"])
        set_mode("graph_answers", "refs_tool")
        record = self.one_run("A")
        self.assertEqual((record["held"], record["reason"]), (False, "call_failed"))
        self.assertTrue(any("diagnostics_workspace" in e and "aggregates" in e for e in record["errors"]),
                        record["errors"])

    def test_in_band_error_fails_the_run(self):
        for mode in ("neighbors_not_found", "neighbors_not_found_text"):
            with self.subTest(mode=mode):
                set_mode("graph_answers", "sweep_answers", "refs_tool", mode)
                record = self.one_run("A", "candidate")
                self.assertEqual((record["held"], record["reason"]), (False, "call_failed"))
                self.assertTrue(any("graph_neighbors" in e and "not_found" in e for e in record["errors"]),
                                record["errors"])

    def test_base_and_calibration_skip_fast_path_calls(self):
        set_mode("graph_answers", "sweep_answers", "refs_tool", "neighbors_not_found")
        record = self.one_run("A", "base")
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual([(t["name"], t["arguments"]) for t in self.tools()], [
            *STATUS, *RESOLVE, ("diagnostics", {"action": "file", "path": MODULE}),
            ("symbol_info", {"symbol": S1}), ("symbol_info", {"symbol": S2}),
            ("graph", {"action": "resolve", "query": S1}), ("graph", {"action": "resolve", "query": S2}),
            ("diagnostics", {"action": "workspace", "max_files": 5000})])
        for key in verdict.GATE_FAST_PATH_LIMITS_S:
            self.assertNotIn(key, record["metrics"])

    def test_check_tool_result_parses_text_json_once(self):
        payload = {"content": [{"type": "text", "text": json.dumps({"result": {"nodes": []}})}]}
        with patch.object(json, "loads", wraps=json.loads) as loads:
            self.assertIsNone(scenarios.check_tool_result(payload, check_error=True))
            self.assertEqual(loads.call_count, 1)

    def test_a_server_that_never_reports_the_graph_ready_fails_the_run(self):
        set_mode("graph_failed")
        record = self.one_run("A")
        self.assertEqual((record["held"], record["reason"]), (False, "backend_failed"))
        set_mode("no_graph")
        record = self.one_run("A")
        self.assertEqual((record["held"], record["reason"]), (False, "backend_failed"))


    def test_answers_are_saved_as_records(self):
        record = self.one_run("A")
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual(sorted(os.listdir(os.path.join(self.run_dir, "answers"))),
                         sorted(f"{name}.json" for name in ANSWERS_A))
        for name in ANSWERS_A:
            saved = read_json(os.path.join(self.run_dir, "answers", f"{name}.json"))
            self.assertEqual((saved["schema"], saved["kind"]), (gate.ANSWER_SCHEMA, gate.ANSWER_KINDS[name]))
            for absent in ("revision", "stale", "reload", "build", "drift_watch", "topology_fingerprint", "query"):
                self.assertNotIn(absent, saved)
            if name == gate.SWEEP_ANSWER:
                self.assertEqual(set(saved), {"schema", "kind", "aggregates"})
            else:
                self.assertEqual(set(saved), {"schema", "kind", "candidates", "total", "total_exact",
                                              "truncated", "providers", "completeness"})
        resolved = read_json(os.path.join(self.run_dir, "answers", "c-graph-resolve.json"))
        self.assertEqual([p["provider"] for p in resolved["providers"]],
                         ["graph", "metadata_listing", "module_index", "module_members", "platform"])
        raw = read_bytes(os.path.join(self.run_dir, "answers", "c-graph-resolve.json"))
        self.assertEqual(raw, json.dumps(json.loads(raw), sort_keys=True, ensure_ascii=False).encode("utf-8"))


class WaitReady(GateCase):
    """`McpRun.wait_ready(on_ready)`: once per backend, at its first `ready`."""

    def test_on_ready_runs_once_per_backend_at_its_first_ready(self):
        set_mode("graph_busy")
        run_id = "gate-x-aaaaaaaaaaaa-A-b1-deadbeef"
        ctx = scenarios.Ctx(binary=self.base_path, root=self.erp, snap=self.erp, env=procs.child_env(run_id),
                            run_dir=os.path.join(self.tmp, "wait"), run_id=run_id, clock=self.clock, points={},
                            snap_meta={})
        os.makedirs(ctx.run_dir)
        run = scenarios.McpRun(ctx, extra_args=("--enable-tool", "references"))
        seen = []
        try:
            run.start()
            run.wait_ready(seen.append)
        finally:
            run.close()
            procs.stop(run_id, self.clock)
            run.reap(True)
        # The graph answered `busy` twice: the diagnostics were ready from the first poll and reported once.
        self.assertEqual(seen, ["diagnostics", "graph"])
        self.assertEqual(self.clock.sleeps, [1.0, 1.0])
        [launch] = self.launches()
        self.assertEqual(launch["argv"][-2:], ["--enable-tool", "references"])


class Order(GateCase):
    def test_the_gate_passes_a_candidate_equal_to_the_base(self):
        code, summary, line = self.gate()
        self.assertEqual((code, summary["verdict"], summary["reasons"]), (0, "pass", []))
        self.assertEqual(line, f"gate=pass reasons=- out={self.data.path('gates', 'g1')}\n")
        self.assertEqual(self.roles(summary), "bcbcbcccc")
        self.assertEqual([r["series"] for r in summary["runs"]], list("AAAAAA") + list("BBB"))
        self.assertEqual([r["run"] for r in summary["runs"]],
                         ["A-b1", "A-c1", "A-b2", "A-c2", "A-b3", "A-c3", "B-c1", "B-c2", "B-c3"])
        self.assertTrue(all(r["held"] and r["foreign_cores"] == 0.0 for r in summary["runs"]))
        self.assertEqual(self.builds, [(BASE_TAG, BASE_TAG), (self.rev(self.repo), "rc")])
        self.assertEqual(summary["base"], {"label": BASE_TAG, "sha": BASE_SHA})
        self.assertEqual(summary["candidate"]["label"], CAND_LABEL)
        self.assertEqual([r["metric"] for r in summary["rows"]],
                         ["graph_ready_s", "graph_ready_cpu_s", "graph_resolve_s", "diagnostics_workspace_s"])
        self.assertEqual(self.decided(summary), {"ok"})
        self.assertEqual([(r["metric"], r["outcome"]) for r in summary["ceilings"]],
                         [("hwm_kb", "ok"), ("references_1_s", "ok"), ("references_2_same_s", "ok"),
                          ("references_3_other_s", "ok"), ("metadata_tree_s", "ok"),
                          ("metadata_subsystem_s", "ok"), ("graph_neighbors_s", "ok")])
        self.assertEqual((summary["answers"]["outcome"], summary["answers"]["control"]), ("ok", True))
        self.assertEqual(summary["noise"]["status"], "current")
        self.assertIsNone(summary["controls"])
        self.assertEqual(summary["protocol"]["pauses_s"], [5.0, 10.0, 5.0])
        for key in ("verdict", "reasons", "rows", "answers", "ceilings", "runs", "noise", "controls", "protocol",
                    "base", "candidate", "started_at", "finished_at"):
            self.assertIn(key, summary)
        self.assertTrue(os.path.isfile(self.data.path("gates", "g1", "report.md")))

    def test_foreign_run_is_redone_in_place(self):
        # The first candidate run has 8 cores of foreign load over its readiness.
        self.script.values["foreign"] = lambda run: 8.0 if (run.role, run.series, run.n, run.attempt) == \
            ("c", "A", 1, 1) else 0.0
        code, summary, _ = self.gate()
        self.assertEqual(self.roles(summary), "bccbcbcccc")
        self.assertEqual([r["run"] for r in summary["runs"][:3]], ["A-b1", "A-c1", "A-c1.2"])
        first = summary["runs"][1]
        self.assertEqual((first["held"], first["reason"], first["foreign_cores"]), (False, "foreign_load", 8.0))
        self.assertTrue(all(r["held"] for r in summary["runs"] if r["run"] != "A-c1"))
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(len(self.launches()), 10)
        self.assertGreater(summary["busy_spent_s"], 0)
        # Redone in the place of the run: the three candidate runs of the round are k = 1, 2, 3.
        self.assertEqual([r["k"] for r in summary["runs"] if r["role"] == "candidate" and r["series"] == "A"],
                         [1, 1, 2, 3])

    def test_two_cores_of_foreign_load_count_and_a_bit_more_does_not(self):
        self.script.values["foreign"] = lambda run: 2.0 if run.n == 1 and run.attempt == 1 else 0.0
        _, summary, _ = self.gate("--ready-only", label="two")
        self.assertEqual(self.roles(summary), "bcbcbc")
        self.assertEqual(summary["runs"][0]["foreign_cores"], 2.0)
        self.script.values["foreign"] = lambda run: 2.01 if run.n == 1 and run.attempt == 1 and run.role == "b" \
            else 0.0
        _, summary, _ = self.gate("--ready-only", label="more")
        self.assertEqual(self.roles(summary), "bbcbcbc")
        self.assertEqual(summary["runs"][0]["reason"], "foreign_load")

    def test_busy_budget_gives_machine_busy(self):
        self.script.values["foreign"] = lambda run: 8.0
        code, summary, _ = self.gate("--busy-budget-min", "0")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(summary["reasons"][0], "machine_busy")
        self.assertEqual([(r["run"], r["reason"]) for r in summary["runs"]], [("A-b1", "foreign_load")])
        self.assertEqual(len(self.launches()), 1, "no run after the budget is spent")

    def test_foreign_runs_spend_the_budget_by_their_own_duration(self):
        # Each run under load takes 100 s of virtual time: 3 minutes allow one redo and stop at the second.
        self.script.values["foreign"] = lambda run: 8.0
        code, summary, _ = self.gate("--busy-budget-min", "3")
        self.assertEqual(summary["reasons"][0], "machine_busy")
        self.assertEqual([r["run"] for r in summary["runs"]], ["A-b1", "A-b1.2"])
        self.assertEqual(summary["busy_spent_s"], 200.0)

    def test_a_budget_spent_to_the_last_second_allows_no_second_attempt(self):
        # "No longer than the budget": a run that took 60 s leaves nothing of a one minute budget.
        self.script.values["wall"] = 60.0
        self.script.values["foreign"] = lambda run: 8.0 if (run.role, run.n, run.attempt) == ("b", 1, 1) else 0.0
        code, summary, _ = self.gate("--ready-only", "--busy-budget-min", "1")
        self.assertEqual((code, summary["reasons"][0]), (2, "machine_busy"))
        self.assertEqual((summary["busy_spent_s"], [r["run"] for r in summary["runs"]]), (60.0, ["A-b1"]))
        code, summary, _ = self.gate("--ready-only", "--busy-budget-min", "2", label="g2")
        self.assertEqual((code, summary["verdict"], summary["busy_spent_s"]), (0, "probe-ok", 60.0))
        self.assertEqual(self.roles(summary), "bbcbcbc")

    def test_a_zero_budget_does_not_stop_a_quiet_machine(self):
        code, summary, _ = self.gate("--ready-only", "--busy-budget-min", "0")
        self.assertEqual((code, summary["verdict"], summary["busy_spent_s"]), (0, "probe-ok", 0.0))

    def test_a_block_stands_when_the_machine_gets_busy_later(self):
        # The work regression is found in the first round; series B then meets foreign load and a spent budget.
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 19.58 if run.role == "c" else None)
        self.script.values["foreign"] = lambda run: 8.0 if run.series == "B" else 0.0
        code, summary, _ = self.gate("--busy-budget-min", "1")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(summary["reasons"][0], "machine_busy")
        self.assertIn("block: graph_resolve_s", summary["reasons"])
        self.assertEqual([r["run"] for r in summary["runs"]][-1], "B-c1")

    def test_waiting_for_a_quiet_machine_spends_the_budget(self):
        self.machine.quiet_of = lambda n: n > 3
        code, summary, _ = self.gate("--ready-only")
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"))
        self.assertEqual(self.clock.sleeps[:3], [5.0, 5.0, 5.0])
        self.assertEqual(summary["busy_spent_s"], 15.0)
        self.assertEqual(self.roles(summary), "bcbcbc")

    def test_a_machine_that_never_quiets_ends_the_gate_without_a_run(self):
        self.machine.quiet_of = lambda n: False
        code, summary, _ = self.gate("--busy-budget-min", "1")
        self.assertEqual((code, summary["verdict"], summary["reasons"][0]), (2, "incomplete", "machine_busy"))
        self.assertEqual(self.clock.sleeps, [5.0] * 12)
        self.assertEqual((summary["runs"], self.launches()), ([], []))

    def test_more_cpu_is_shown_and_decides_nothing(self):
        for number, (args, verdict_ok) in enumerate((((), "pass"), (("--ready-only",), "probe-ok"))):
            with self.subTest(args=args):
                self.script.values["cpu"] = lambda run: 80.0 if run.role == "c" else 40.0
                code, summary, _ = self.gate(*args, label=f"cpu{number}")
                self.assertEqual((code, summary["verdict"]), (0, verdict_ok))
                cpu = self.row(summary, "graph_ready_cpu_s")
                self.assertEqual((cpu["kind"], cpu["outcome"], cpu["limit"]), ("observation", "observation", None))
                self.assertAlmostEqual(cpu["delta"], 1.0)
                self.assertNotIn("basis", cpu)
                self.assertEqual(summary["record_confirmation"]["requested"], False)
                with open(self.data.path("gates", f"cpu{number}", "report.md"), encoding="utf-8") as fh:
                    report = fh.read()
                self.assertRegex(report, r"\| graph_ready_cpu_s \| observation \| 40\.000 \| 80\.000 \| \+100\.0% \| 1\.0% \| - \| "
                                         r"- \| наблюдение; на вердикт не влияет \|")
                self.assertNotIn("рост CPU", report)

    def test_more_work_without_a_shorter_wait_blocks_and_the_report_says_why(self):
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 17.8 * 1.24 if run.role == "c" else None)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "graph_resolve_s")["basis"], "growth_not_repaid")
        self.assertEqual(self.row(summary, "graph_ready_s")["outcome"], "ok")
        with open(self.data.path("gates", "g1", "report.md"), encoding="utf-8") as fh:
            report = fh.read()
        self.assertIn("блок: рост graph_resolve_s больше 5 % не окуплен сокращением стены", report)
        self.assertIn("Δ стены +0.0%, Δ graph_resolve_s +24.0%", report)

    def test_more_resolve_time_for_a_shorter_wait_passes_and_the_report_says_why(self):
        self.script.values["wall"] = candidate_slower(0.55)
        self.script.values["elapsed"] = lambda run, name: \
            1.0509 * self.script.ELAPSED[name] if name == "graph_resolve" and run.role == "c" else None
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        resolve = self.row(summary, "graph_resolve_s")
        self.assertEqual((resolve["outcome"], resolve["basis"]), ("ok", "growth_traded"))
        self.assertAlmostEqual(resolve["delta"], 0.0509)
        self.assertAlmostEqual(resolve["wall_delta"], -0.45)
        with open(self.data.path("gates", "g1", "report.md"), encoding="utf-8") as fh:
            report = fh.read()
        self.assertIn("graph_resolve_s: рост graph_resolve_s принят как размен на ускорение", report)
        self.assertIn("Δ стены -45.0%, Δ graph_resolve_s +5.1%", report)

    def test_a_wait_regression_above_a_small_noise_blocks_without_a_second_round(self):
        self.script.values["wall"] = candidate_slower(1.5)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        wall = self.row(summary, "graph_ready_s")
        self.assertEqual(wall["outcome"], "block")
        self.assertNotIn("confirm", wall)
        self.assertEqual(self.row(summary, "graph_ready_cpu_s")["outcome"], "observation")
        self.assertEqual(len([r for r in summary["runs"] if r["series"] == "A"]), 6)

    def test_a_regression_of_resolve_or_sweep_blocks(self):
        for call in ("graph_resolve", "diagnostics_workspace"):
            with self.subTest(call=call):
                self.script.values["elapsed"] = lambda run, name, call=call: \
                    1.2 * self.script.ELAPSED[name] if name == call and run.role == "c" else None
                code, summary, _ = self.gate(label=f"g-{call}")
                self.assertEqual((code, summary["verdict"]), (1, "block"))
                self.assertEqual(self.row(summary, f"{call}_s")["outcome"], "block")


class Confirmation(GateCase):
    wall_noise = 0.18

    def wall(self, first, second):
        return lambda run: 100.0 if run.role == "b" else (first if run.n <= 3 else second) if run.series == "A" \
            else 100.0

    def test_a_shift_within_the_noise_is_noise_and_needs_no_second_round(self):
        # The measurement of 2026-10-29: Δ = 17.6 % at a noise of 18 %.
        self.script.values["wall"] = self.wall(117.6, 117.6)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(self.row(summary, "graph_ready_s")["outcome"], "noise")
        self.assertEqual(self.roles(summary), "bcbcbcccc")

    def test_a_shift_above_the_noise_is_confirmed_by_three_more_pairs(self):
        self.script.values["wall"] = self.wall(120.0, 119.0)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual([r["run"] for r in summary["runs"]],
                         ["A-b1", "A-c1", "A-b2", "A-c2", "A-b3", "A-c3", "B-c1", "B-c2", "B-c3",
                          "A-b4", "A-c4", "A-b5", "A-c5", "A-b6", "A-c6", "B-c4", "B-c5", "B-c6"])
        wall = self.row(summary, "graph_ready_s")
        self.assertEqual(wall["outcome"], "block")
        self.assertAlmostEqual(wall["delta"], 0.20)
        self.assertAlmostEqual(wall["confirm"]["delta"], 0.19)
        self.assertEqual(wall["confirm"]["base"]["value"], 100.0)

    def test_a_shift_the_second_round_does_not_repeat_is_noise(self):
        self.script.values["wall"] = self.wall(120.0, 110.0)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        wall = self.row(summary, "graph_ready_s")
        self.assertEqual(wall["outcome"], "noise")
        self.assertAlmostEqual(wall["confirm"]["delta"], 0.10)

    def test_a_busy_machine_in_the_confirming_round_leaves_the_gate_incomplete(self):
        self.script.values["wall"] = self.wall(120.0, 120.0)
        self.script.values["foreign"] = lambda run: 8.0 if (run.role, run.n, run.attempt) == ("b", 4, 1) else 0.0
        code, summary, _ = self.gate("--busy-budget-min", "1")
        self.assertEqual((code, summary["verdict"], summary["reasons"][0]), (2, "incomplete", "machine_busy"))
        self.assertEqual(self.row(summary, "graph_ready_s")["outcome"], "confirm")
        self.assertEqual(summary["runs"][-1]["run"], "A-b4")
        self.assertEqual([r["run"] for r in summary["runs"] if r["series"] == "B"], ["B-c1", "B-c2", "B-c3"])

    def test_the_confirming_round_does_not_decide_the_work_metrics(self):
        # Resolve +10 % is a block of its own; the wall confirmation only keeps the wall row.
        self.script.values["wall"] = self.wall(120.0, 100.0)
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 19.58 if run.role == "c" else None)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "graph_resolve_s")["outcome"], "block")
        self.assertEqual(self.row(summary, "graph_ready_s")["outcome"], "noise")


class Answers(GateCase):
    def test_answers_equal_differ_and_control(self):
        # Equal.
        _, summary, _ = self.gate(label="equal")
        self.assertEqual((summary["answers"]["outcome"], summary["answers"]["new_codes"]), ("ok", []))
        self.assertTrue(all(not p["differ"] for p in summary["answers"]["pairs"]))
        self.assertEqual(len(summary["answers"]["pairs"]), 3)
        # One more code on the candidate: listed as new, the verdict stays.
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=sweep_extra_code")
        code, summary, _ = self.gate(label="extra")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertNotIn("answers_differ", summary["reasons"])
        self.assertEqual(summary["answers"]["outcome"], "ok")
        self.assertEqual(summary["answers"]["new_codes"], [{"code": "X", "count": 1, "files_affected": 1}])
        self.assertEqual([p["differ"] for p in summary["answers"]["pairs"]], [[]] * 3)
        report = self.report("extra")
        self.assertIn("## Новые коды", report)
        self.assertIn("| X | 1 | 1 |", report)
        # The same codes, one count apart: listed as changed, the verdict stays.
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=sweep_other_count")
        code, summary, _ = self.gate(label="count")
        self.assertEqual((code, summary["verdict"], summary["answers"]["outcome"]), (0, "pass", "ok"))
        self.assertEqual([c["code"] for c in summary["answers"]["changed_codes"]], ["BSL001"])
        self.assertIn("| BSL001 |", self.report("count"))
        # A resolve answer that differs byte for byte still blocks.
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=resolve_other")
        code, summary, _ = self.gate(label="resolve")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertIn("answers_differ", summary["reasons"])
        self.assertEqual(summary["answers"]["outcome"], "block")
        # Answers that cannot differ: the control has nothing to tell them apart with.
        set_mode("graph_answers_same", "sweep_answers", "refs_tool")
        code, summary, _ = self.gate(label="control")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertIn("answers_control", summary["reasons"])
        self.assertEqual((summary["answers"]["outcome"], summary["answers"]["control"]), ("incomplete", False))

    def report(self, label):
        with open(self.data.path("gates", label, "report.md"), encoding="utf-8") as fh:
            return fh.read()

    def test_a_source_that_did_not_answer_is_not_a_difference(self):
        for switch, state in (("graph_source_not_ready_short", "not_ready"),
                              ("graph_source_failed_short", "failed")):
            with self.subTest(state=state):
                set_mode(*self.modes.split(","), f"{CAND_LABEL}={switch}")
                code, summary, _ = self.gate(label=f"gap-{state}")
                self.assertEqual((code, summary["verdict"], summary["answers"]["outcome"]),
                                 (2, "incomplete", "incomplete"))
                self.assertIn("answers_unconsulted", summary["reasons"])
                self.assertNotIn("answers_differ", summary["reasons"])
                self.assertTrue(all(r["held"] for r in summary["runs"]), summary["runs"])
                self.assertEqual([p["differ"] for p in summary["answers"]["pairs"]], [[]] * 3)
                named = [n for n in summary["answers"]["unconsulted"] if n["answer"] == "c-graph-resolve"]
                self.assertTrue(named)
                for entry in named:
                    self.assertEqual((entry["base"], entry["candidate"]), ([], [{"provider": "graph", "state": state}]))

    def test_a_source_gap_keeps_the_measured_metrics(self):
        _, clean, _ = self.gate(label="clean")
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=graph_source_not_ready_short")
        _, gapped, _ = self.gate(label="gap-metrics")
        self.assertEqual((gapped["answers"]["outcome"], gapped["answers"]["control"]), ("incomplete", True))
        self.assertEqual(gapped["rows"], clean["rows"])
        self.assertEqual(gapped["ceilings"], clean["ceilings"])

    def test_a_gap_that_leaves_the_answer_equal_leaves_the_gate_incomplete(self):
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=graph_source_not_ready")
        code, summary, _ = self.gate(label="equal-gap")
        self.assertEqual((code, summary["verdict"], summary["answers"]["outcome"]), (2, "incomplete", "incomplete"))
        self.assertEqual(summary["answers"]["pairs"][0]["differ"], [])

    def test_a_gap_in_the_base_answer_is_not_a_difference(self):
        set_mode(*self.modes.split(","), f"{BASE_TAG}=graph_source_not_ready_short")
        code, summary, _ = self.gate(label="base-gap")
        self.assertEqual((code, summary["verdict"], summary["answers"]["outcome"]), (2, "incomplete", "incomplete"))
        self.assertEqual(summary["answers"]["pairs"][0]["differ"], [])
        named = [n for n in summary["answers"]["unconsulted"] if n["answer"] == "c-graph-resolve"][0]
        self.assertEqual(named["base"], [{"provider": "graph", "state": "not_ready"}])
        self.assertEqual(named["candidate"], [])

    def test_an_answer_that_names_no_providers_fails_the_run(self):
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=graph_no_providers")
        record = self.one_run("A", "candidate")
        self.assertEqual((record["held"], record["reason"]), (False, "call_failed"))
        self.assertTrue(any("names no providers" in e for e in record["errors"]), record["errors"])

    def test_a_malformed_envelope_does_not_lose_the_gate(self):
        # A valid body with a non-object `freshness` must not kill the gate before
        # summary.json: the record reads it as no completeness at all.
        set_mode(*self.modes.split(","), f"{BASE_TAG}=graph_freshness_not_a_dict",
                 f"{CAND_LABEL}=graph_freshness_not_a_dict")
        code, summary, _ = self.gate(label="malformed")
        self.assertEqual((code, summary["verdict"]), (0, "pass"), summary["reasons"])
        self.assertTrue(os.path.isfile(self.data.path("gates", "malformed", "summary.json")))
        first = next(r for r in summary["runs"] if r["held"])
        saved = read_json(os.path.join(first["dir"], "answers", "c-graph-resolve.json"))
        self.assertIsNone(saved["completeness"])
        self.assertTrue(saved["providers"])

    def test_the_gap_is_named_in_summary_and_report(self):
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=graph_source_not_ready_short")
        code, summary, _ = self.gate(label="named")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertIn("answers_unconsulted", summary["reasons"])
        self.assertEqual([n["answer"] for n in summary["answers"]["unconsulted"]],
                         list(gate.RESOLVE_ANSWERS) * len(summary["answers"]["pairs"]))
        self.assertEqual(summary["answers"]["unconsulted"][0]["candidate"],
                         [{"provider": "graph", "state": "not_ready"}])
        report = self.report("named")
        self.assertIn("не сравнено: c-graph-resolve (кандидат: graph not_ready)", report)
        self.assertIn("Состояния `not_asked` и `unavailable` пробелом не считаются.", report)


class AnswerFiles(unittest.TestCase):
    """`compare_answers` on answer records: what counts as a difference."""

    SWEEP = [{"code": "A", "count": 1, "files_affected": 1, "severity": "warning"},
             {"code": "B", "count": 2, "files_affected": 2, "severity": "error"}]

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="perf-nightly-test-")
        self.addCleanup(self._tmp.cleanup)
        self.count = 0

    @staticmethod
    def complete():
        return {"status": "complete", "codes": []}

    @staticmethod
    def partial(*codes):
        return {"status": "partial", "codes": list(codes or (gate.ANSWER_GAP_REASON,))}

    def resolve(self, name, candidates, providers=None, completeness=None, **fields):
        record = {"schema": gate.ANSWER_SCHEMA, "kind": "resolve", "candidates": candidates,
                  "total": len(candidates), "total_exact": True, "truncated": False,
                  "providers": sorted(
                      providers if providers is not None else
                      [{"provider": "graph", "state": "answered"}, {"provider": "platform", "state": "answered"}],
                      key=lambda p: (p["provider"], p["state"])),
                  "completeness": self.complete() if completeness is None else completeness}
        record.update(fields)
        return record

    @staticmethod
    def sweep(aggregates):
        return {"schema": gate.ANSWER_SCHEMA, "kind": "sweep", "aggregates": aggregates}

    def launch(self, held=True, **override):
        self.count += 1
        answers = {name: self.resolve(name, [{"id": f"{name}-{i}"} for i in range(2)])
                   for name in gate.RESOLVE_ANSWERS}
        answers["c-graph-resolve-extra-0"] = self.resolve("c-graph-resolve-extra-0", [{"id": "x0"}])
        answers["c-graph-resolve-extra-1"] = self.resolve("c-graph-resolve-extra-1", [{"id": "x1"}])
        answers[gate.SWEEP_ANSWER] = self.sweep(self.SWEEP)
        answers.update(override)
        run_dir = os.path.join(self._tmp.name, f"run{self.count}")
        for name, value in answers.items():
            if value is not None:
                gate._write_answer(run_dir, name, value)
        return {"run": f"run{self.count}", "dir": run_dir, "held": held}

    def compare(self, base=None, cand=None):
        return gate.compare_answers([(self.launch(**(base or {})), self.launch(**(cand or {})))])

    def test_equal_answers_with_a_working_control_are_ok(self):
        result = self.compare()
        self.assertEqual((result["outcome"], result["control"], result["new_codes"], result["vanished_codes"],
                          result["changed_codes"]), ("ok", True, [], [], []))

    SWEEP = [{"code": "A", "count": 1, "files_affected": 1, "severity": "warning"},
             {"code": "B", "count": 2, "files_affected": 2, "severity": "error"}]

    @staticmethod
    def fields(aggregate):
        return {k: v for k, v in aggregate.items() if k != "code"}

    def sweep_of(self, cand):
        result = self.compare(cand={gate.SWEEP_ANSWER: self.sweep(cand)})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"]), ("ok", []))
        return result

    def test_a_new_code_is_listed_and_does_not_block(self):
        added = [{"code": "C", "count": 160, "files_affected": 92, "severity": "hint"},
                 {"code": "D", "count": 3, "files_affected": 1, "severity": "error"}]
        result = self.sweep_of([*self.SWEEP, *added])
        self.assertEqual(result["new_codes"], [{"code": "C", "count": 160, "files_affected": 92},
                                               {"code": "D", "count": 3, "files_affected": 1}])
        self.assertEqual((result["vanished_codes"], result["changed_codes"]), ([], []))
        self.assertEqual(result["pairs"][0]["new"], ["C", "D"])

    def test_a_vanished_code_is_listed_and_does_not_block(self):
        result = self.sweep_of([self.SWEEP[0]])
        self.assertEqual(result["vanished_codes"], [{"code": "B", "count": 2, "files_affected": 2}])
        self.assertEqual((result["new_codes"], result["changed_codes"]), ([], []))

    def test_a_changed_code_is_listed_with_both_sides_and_does_not_block(self):
        variants = {"count": {**self.SWEEP[0], "count": 2}, "files_affected": {**self.SWEEP[0], "files_affected": 5},
                    "severity": {**self.SWEEP[0], "severity": "hint"}}
        for name, changed in variants.items():
            with self.subTest(name=name):
                result = self.sweep_of([changed, self.SWEEP[1]])
                self.assertEqual(result["changed_codes"], [{"code": "A", "base": self.fields(self.SWEEP[0]),
                                                            "candidate": self.fields(changed)}])
                self.assertEqual((result["new_codes"], result["vanished_codes"]), ([], []))

    def test_a_code_changing_differently_in_two_pairs_keeps_both_rows(self):
        pairs = [(self.launch(), self.launch(**{gate.SWEEP_ANSWER: self.sweep(
            [{**self.SWEEP[0], "count": count}, self.SWEEP[1]])}))
                 for count in (2, 3)]
        result = gate.compare_answers(pairs)
        self.assertEqual((result["outcome"], [c["candidate"]["count"] for c in result["changed_codes"]]),
                         ("ok", [2, 3]))

    def test_new_vanished_and_changed_codes_together_leave_the_outcome_ok(self):
        result = self.sweep_of([{**self.SWEEP[0], "count": 9},
                                {"code": "C", "count": 1, "files_affected": 1, "severity": "hint"}])
        self.assertEqual(([c["code"] for c in result["new_codes"]], [c["code"] for c in result["vanished_codes"]],
                          [c["code"] for c in result["changed_codes"]]), (["C"], ["B"], ["A"]))

    def test_a_resolve_answer_that_differs_byte_for_byte_blocks(self):
        for name in gate.RESOLVE_ANSWERS:
            with self.subTest(name=name):
                other = [{"id": "x0"}, {"id": "more"}] if name == "c-graph-resolve-extra-0" else [{"id": "other"}]
                result = self.compare(cand={name: self.resolve(name, other)})
                self.assertEqual(result["outcome"], "block")
                self.assertEqual(result["pairs"][0]["differ"], [name])

    def test_an_answer_one_side_lacks_differs(self):
        result = self.compare(cand={"d-graph-resolve-3": None})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"]), ("block", ["d-graph-resolve-3"]))

    def test_the_control_wants_two_different_non_empty_extra_answers(self):
        # Both sides give the same answers, so only the control can tell.
        for name, extra in (("equal", {"c-graph-resolve-extra-1": self.resolve("c-graph-resolve-extra-1", [{"id": "x0"}])}),
                            ("empty second", {"c-graph-resolve-extra-1": self.resolve("c-graph-resolve-extra-1", [])}),
                            ("empty first", {"c-graph-resolve-extra-0": self.resolve("c-graph-resolve-extra-0", [])}),
                            ("both empty", {"c-graph-resolve-extra-0": self.resolve("c-graph-resolve-extra-0", []),
                                            "c-graph-resolve-extra-1": self.resolve("c-graph-resolve-extra-1", [])}),
                            ("missing", {"c-graph-resolve-extra-1": None})):
            with self.subTest(name=name):
                result = self.compare(base=extra, cand=extra)
                self.assertEqual((result["outcome"], result["control"], result["pairs"][0]["differ"]),
                                 ("incomplete", False, []))

    def test_a_difference_outranks_a_missing_control(self):
        result = self.compare(cand={"c-graph-resolve-extra-1": self.resolve("c-graph-resolve-extra-1", [{"id": "x0"}]),
                                    "d-graph-resolve-3": self.resolve("d-graph-resolve-3", [])})
        self.assertEqual(result["outcome"], "block")

    def test_a_pair_with_a_run_that_did_not_hold_is_not_compared(self):
        bad_base = self.launch(held=False, **{gate.SWEEP_ANSWER: self.sweep([])})
        good = (self.launch(), self.launch())
        result = gate.compare_answers([(bad_base, self.launch()), good])
        self.assertEqual((result["outcome"], len(result["pairs"])), ("ok", 1))
        self.assertEqual(gate.compare_answers([(bad_base, self.launch())])["pairs"], [])
        self.assertEqual(gate.compare_answers([])["outcome"], "incomplete")

    def test_the_control_reads_the_first_candidate_run_that_held(self):
        same = {"c-graph-resolve-extra-1": self.resolve("c-graph-resolve-extra-1", [{"id": "x0"}])}
        control_ok = (self.launch(), self.launch())
        no_control = (self.launch(**same), self.launch(**same))
        self.assertEqual(gate.compare_answers([(self.launch(), self.launch(held=False)), control_ok])["outcome"],
                         "ok")
        self.assertEqual(gate.compare_answers([no_control, control_ok])["outcome"], "incomplete")

    # -- the record and the gap --------------------------------------------------------

    def full_envelope(self):
        return {"structuredContent": {
            "revision": 7, "stale": False, "reload": "none", "query": "x",
            "topology_fingerprint": "0123456789abcdef", "build": {"commit": "abc", "committed": True},
            "drift_watch": {"watched": True},
            "result": {"candidates": [{"id": "b"}, {"id": "a"}], "total": 2, "total_exact": True,
                       "truncated": False,
                       "providers": [{"provider": "platform", "state": "answered"},
                                     {"provider": "graph", "state": "answered"}]},
            "freshness": {"revision": 7, "stale": False, "source": "name_dictionary",
                          "completeness": {"status": "partial", "reasons": [
                              {"code": "result_cap", "detail": "capped"},
                              {"code": "index_building", "detail": "prose"},
                              {"code": "result_cap", "detail": "again"}]}}}}

    def test_the_record_carries_exactly_the_compared_fields(self):
        record = gate._answer_record("resolve", "candidates", self.full_envelope())
        self.assertEqual(set(record), {"schema", "kind", "candidates", "total", "total_exact", "truncated",
                                       "providers", "completeness"})
        self.assertEqual((record["schema"], record["kind"]), (gate.ANSWER_SCHEMA, "resolve"))
        self.assertEqual(record["candidates"], [{"id": "b"}, {"id": "a"}], "the rank order is the answer")
        self.assertEqual((record["total"], record["total_exact"], record["truncated"]), (2, True, False))
        self.assertEqual(record["providers"], [{"provider": "graph", "state": "answered"},
                                               {"provider": "platform", "state": "answered"}])
        self.assertEqual(record["completeness"], {"status": "partial", "codes": ["index_building", "result_cap"]})

    def test_a_malformed_envelope_reads_as_absent_fields(self):
        body, value = gate._answer_body({"structuredContent": "building"}, "candidates")
        self.assertEqual((body, value), ({}, None))
        self.assertIsNone(gate._completeness({"structuredContent": {"freshness": "building"}}))
        self.assertEqual(gate._completeness({"structuredContent": {"freshness": {"completeness": {
            "status": "partial", "reasons": 5}}}}), {"status": "partial", "codes": []})
        record = gate._answer_record("resolve", "candidates", {
            "structuredContent": {"result": {"candidates": [{"id": "a"}], "providers": [
                {"provider": "graph", "state": "answered"}]}, "freshness": [1]}})
        self.assertEqual((record["candidates"], record["completeness"]), ([{"id": "a"}], None))

    def test_the_record_is_canonical_and_stable(self):
        run_dir = os.path.join(self._tmp.name, "stable")
        gate._write_answer(run_dir, "c-graph-resolve", gate._answer_record("resolve", "candidates", self.full_envelope()))
        first = read_bytes(os.path.join(run_dir, "answers", "c-graph-resolve.json"))
        gate._write_answer(run_dir, "c-graph-resolve", gate._answer_record("resolve", "candidates", self.full_envelope()))
        self.assertEqual(read_bytes(os.path.join(run_dir, "answers", "c-graph-resolve.json")), first)
        self.assertEqual(json.loads(first)["candidates"], [{"id": "b"}, {"id": "a"}])

    def test_an_unconsulted_provider_does_not_differ(self):
        gapped = self.resolve("c-graph-resolve", [{"id": "other"}],
                              providers=[{"provider": "graph", "state": "not_ready"},
                                         {"provider": "platform", "state": "answered"}])
        result = self.compare(cand={"c-graph-resolve": gapped})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"]), ("incomplete", []))
        [named] = result["unconsulted"]
        self.assertEqual((named["pair"], named["answer"], named["base"], named["candidate"]),
                         (result["pairs"][0]["pair"], "c-graph-resolve", [],
                          [{"provider": "graph", "state": "not_ready"}]))

    def test_a_failed_provider_is_a_gap(self):
        gapped = self.resolve("c-graph-resolve", [{"id": "other"}],
                              providers=[{"provider": "graph", "state": "failed"},
                                         {"provider": "platform", "state": "answered"}])
        result = self.compare(cand={"c-graph-resolve": gapped})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"]), ("incomplete", []))
        self.assertEqual(result["unconsulted"][0]["candidate"], [{"provider": "graph", "state": "failed"}])

    def test_an_index_building_reason_without_a_state_gap_is_a_gap(self):
        gapped = self.resolve("c-graph-resolve", [{"id": "other"}], completeness=self.partial())
        result = self.compare(cand={"c-graph-resolve": gapped})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"]), ("incomplete", []))
        self.assertEqual(result["unconsulted"][0]["candidate"], [{"provider": None, "state": "index_building"}])

    def test_result_cap_is_not_a_gap(self):
        capped = self.resolve("c-graph-resolve", [{"id": "other"}], truncated=True,
                              completeness=self.partial("result_cap"))
        result = self.compare(cand={"c-graph-resolve": capped})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"], result["unconsulted"]),
                         ("block", ["c-graph-resolve"], []))

    def test_not_asked_and_unavailable_providers_are_compared(self):
        compared = self.resolve("c-graph-resolve", [{"id": "other"}],
                                providers=[{"provider": "graph", "state": "unavailable"},
                                           {"provider": "platform", "state": "not_asked"}])
        result = self.compare(cand={"c-graph-resolve": compared})
        self.assertEqual((result["outcome"], result["pairs"][0]["differ"], result["unconsulted"]),
                         ("block", ["c-graph-resolve"], []))

    def test_a_difference_outranks_a_gap_in_another_answer_or_pair(self):
        gapped = self.resolve("c-graph-resolve", [{"id": "other"}],
                              providers=[{"provider": "graph", "state": "failed"},
                                         {"provider": "platform", "state": "answered"}])
        with self.subTest("another answer of the same pair"):
            result = self.compare(cand={"c-graph-resolve": gapped,
                                        "c-graph-resolve-extra-0": self.resolve("c-graph-resolve-extra-0",
                                                                                [{"id": "other"}])})
            self.assertEqual((result["outcome"], result["pairs"][0]["differ"]),
                             ("block", ["c-graph-resolve-extra-0"]))
            self.assertEqual([named["answer"] for named in result["unconsulted"]], ["c-graph-resolve"])
        with self.subTest("another pair"):
            differ = (self.launch(), self.launch(**{"c-graph-resolve": self.resolve("c-graph-resolve",
                                                                                     [{"id": "other"}])}))
            gap = (self.launch(), self.launch(**{"c-graph-resolve": gapped}))
            result = gate.compare_answers([differ, gap])
            self.assertEqual((result["outcome"], len(result["pairs"])), ("block", 2))
            self.assertEqual(result["pairs"][1]["differ"], [])
            self.assertEqual([named["answer"] for named in result["unconsulted"]], ["c-graph-resolve"])

    def test_an_answer_of_another_schema_is_refused(self):
        base, cand = self.launch(), self.launch()
        with open(os.path.join(cand["dir"], "answers", "d-graph-resolve-3.json"), "wb") as fh:
            fh.write(json.dumps([{"id": "x"}]).encode("utf-8"))
        with self.assertRaises(HarnessError) as caught:
            gate.compare_answers([(base, cand)])
        self.assertEqual(caught.exception.reason, "answers_schema")

    def test_the_sweep_delta_is_read_from_the_record(self):
        result = self.compare(cand={gate.SWEEP_ANSWER: self.sweep(
            [{**self.SWEEP[0], "count": 9},
             {"code": "C", "count": 1, "files_affected": 1, "severity": "hint"}])})
        self.assertEqual((result["outcome"], [c["code"] for c in result["new_codes"]],
                          [c["code"] for c in result["vanished_codes"]],
                          [c["code"] for c in result["changed_codes"]]), ("ok", ["C"], ["B"], ["A"]))


def run_record(metrics, held=True, reason=None):
    return {"k": 1, "runs": 3, "held": held, "reason": reason, "metrics": metrics, "calls": []}


class Ceilings(GateCase):
    def series_a(self, *peaks, fast=(0.02, 0.03, 0.01)):
        return [run_record({"hwm_kb": p, "metadata_tree_s": fast[0], "metadata_subsystem_s": fast[1],
                            "graph_neighbors_s": fast[2]}) for p in peaks]

    def series_b(self, peaks=(1, 1, 1), refs=(60.0, 30.0, 50.0)):
        return [run_record({"hwm_kb": p, "references_1_s": refs[0], "references_2_same_s": refs[1],
                            "references_3_other_s": refs[2]}) for p in peaks]

    def outcomes(self, a, b):
        return {r["metric"]: r["outcome"] for r in gate.ceiling_rows(a, b)}

    def test_ceilings(self):
        ok = self.series_a(1, 1, 1)
        self.assertEqual(set(self.outcomes(ok, self.series_b()).values()), {"ok"})
        # The peak: any run of any series, strictly above 7168 MiB.
        self.assertEqual(self.outcomes(self.series_a(1, LIMIT_KB, 1), self.series_b())["hwm_kb"], "ok")
        self.assertEqual(self.outcomes(self.series_a(1, LIMIT_KB + 1, 1), self.series_b())["hwm_kb"], "block")
        self.assertEqual(self.outcomes(ok, self.series_b((1, 1, LIMIT_KB + 1)))["hwm_kb"], "block")
        self.assertEqual(self.outcomes(ok, self.series_b((LIMIT_KB, 1, 1)))["hwm_kb"], "ok")
        # The medians of the three references calls: 67.7, 32.3 and 59.5 s are still ok.
        for index, (key, limit) in enumerate((("references_1_s", 67.7), ("references_2_same_s", 32.3),
                                              ("references_3_other_s", 59.5))):
            refs = [60.0, 30.0, 50.0]
            with self.subTest(key=key):
                refs[index] = limit
                self.assertEqual(self.outcomes(ok, self.series_b(refs=refs))[key], "ok")
                refs[index] = round(limit + 0.1, 1)
                self.assertEqual(self.outcomes(ok, self.series_b(refs=refs))[key], "block")
                self.assertEqual({k: v for k, v in self.outcomes(ok, self.series_b(refs=refs)).items()
                                  if k != key}.values().__len__(), 6)
        # The medians of the three Series-A fast-path calls: 0.5, 0.5 and 0.5 s are still ok.
        for index, (key, limit) in enumerate((("metadata_tree_s", 0.5), ("metadata_subsystem_s", 0.5),
                                              ("graph_neighbors_s", 0.5))):
            fast = [0.02, 0.03, 0.01]
            with self.subTest(key=key):
                fast[index] = limit
                self.assertEqual(self.outcomes(self.series_a(1, 1, 1, fast=fast), self.series_b())[key], "ok")
                fast[index] = round(limit + 0.01, 2)
                self.assertEqual(self.outcomes(self.series_a(1, 1, 1, fast=fast), self.series_b())[key], "block")
        # A median, not a worst run: one slow run of three does not block.
        b = [run_record({"hwm_kb": 1, "references_1_s": v, "references_2_same_s": 1.0, "references_3_other_s": 1.0})
             for v in (67.7, 67.7, 99.0)]
        self.assertEqual(self.outcomes(ok, b)["references_1_s"], "ok")
        b = [run_record({"hwm_kb": 1, "references_1_s": v, "references_2_same_s": 1.0, "references_3_other_s": 1.0})
             for v in (67.8, 67.8, 1.0)]
        self.assertEqual(self.outcomes(ok, b)["references_1_s"], "block")
        a = [run_record({"hwm_kb": 1, "metadata_tree_s": v, "metadata_subsystem_s": 0.03, "graph_neighbors_s": 0.01})
             for v in (0.02, 0.02, 11.6)]
        self.assertEqual(self.outcomes(a, self.series_b())["metadata_tree_s"], "ok")
        a = [run_record({"hwm_kb": 1, "metadata_tree_s": v, "metadata_subsystem_s": 0.03, "graph_neighbors_s": 0.01})
             for v in (0.6, 0.6, 0.02)]
        self.assertEqual(self.outcomes(a, self.series_b())["metadata_tree_s"], "block")

    def test_a_series_that_did_not_hold_leaves_no_ceiling_decision(self):
        failed = self.series_b()
        failed[1].update(held=False, reason="call_failed")
        outcomes = self.outcomes(self.series_a(1, 1, 1), failed)
        self.assertEqual({outcomes[k] for k in ("hwm_kb", "references_1_s", "references_2_same_s",
                                                 "references_3_other_s")}, {"block"})
        self.assertEqual({outcomes[k] for k in verdict.GATE_FAST_PATH_LIMITS_S}, {"ok"})
        missing = self.outcomes(self.series_a(1, 1, 1), [])
        self.assertEqual({missing[k] for k in ("hwm_kb", "references_1_s", "references_2_same_s",
                                                "references_3_other_s")}, {"incomplete"})
        self.assertEqual(self.outcomes(self.series_a(1, 1, 1), self.series_b())["hwm_kb"], "ok")

    def test_the_ceilings_decide_the_gate(self):
        self.script.values["hwm_kb"] = lambda run: LIMIT_KB + 1 if run.series == "B" else 1 << 20
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "hwm_kb")["outcome"], "block")
        self.assertEqual(self.row(summary, "hwm_kb")["candidate"]["value"], LIMIT_KB + 1)
        self.script.values["hwm_kb"] = LIMIT_KB
        self.script.values["elapsed"] = lambda run, call: 67.8 if call == "references_1" else None
        code, summary, _ = self.gate(label="g2")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "hwm_kb")["outcome"], "ok")
        self.assertEqual(self.row(summary, "references_1_s")["outcome"], "block")
        self.assertEqual(self.row(summary, "references_2_same_s")["outcome"], "ok")
        self.script.values["elapsed"] = lambda run, call: 0.6 if call == "metadata_tree" and run.role == "c" else None
        code, summary, _ = self.gate(label="g3")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "metadata_tree_s")["outcome"], "block")
        self.assertEqual(self.row(summary, "metadata_subsystem_s")["outcome"], "ok")
        self.assertEqual(self.row(summary, "graph_neighbors_s")["outcome"], "ok")

    def test_missing_fast_path_metric_is_incomplete_not_block(self):
        legacy_a = [run_record({"hwm_kb": 1}) for _ in range(3)]
        outcomes = self.outcomes(legacy_a, self.series_b())
        self.assertEqual({outcomes[k] for k in verdict.GATE_FAST_PATH_LIMITS_S}, {"incomplete"})
        self.assertEqual(outcomes["hwm_kb"], "ok")
        bad_a = [run_record({"hwm_kb": 1, "metadata_tree_s": None, "metadata_subsystem_s": 0.03,
                             "graph_neighbors_s": 0.01}) for _ in range(3)]
        self.assertEqual(self.outcomes(bad_a, self.series_b())["metadata_tree_s"], "block")
        mixed_a = self.series_a(1, 1, 1)
        del mixed_a[0]["metrics"]["metadata_tree_s"]
        mixed_a[1]["metrics"]["metadata_tree_s"] = None
        self.assertEqual(self.outcomes(mixed_a, self.series_b())["metadata_tree_s"], "block")

    def test_old_protocol_without_fast_path_calls_is_incomparable(self):
        doc = read_json(self.baseline_path)
        doc["protocol"].pop("fast_path_calls")
        old_path = os.path.join(self.tmp, "old-baseline.json")
        write_json(old_path, doc)
        baseline = gate.Baseline(old_path)
        self.assertEqual(baseline.incomparable(baseline.profile), ["record_protocol_mismatch:fast_path_calls"])


class FailedSides(GateCase):
    def test_failed_side_outcomes(self):
        # The candidate's server exits after `initialize`: the gate blocks.
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=cand_crash")
        code, summary, _ = self.gate(label="cand")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.decided(summary), {"block"})
        self.assertEqual({r["reason"] for r in summary["runs"] if r["role"] == "candidate"}, {"server_failed"})
        self.assertTrue(all(r["held"] for r in summary["runs"] if r["role"] == "base"))
        # The base's server does: no decision, never `pass` (the nightly table says `fixed` for it).
        set_mode(*self.modes.split(","), f"{BASE_TAG}=cand_crash")
        code, summary, _ = self.gate(label="base")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(self.decided(summary), {"incomplete"})
        self.assertNotIn("block", {r["outcome"] for r in summary["rows"] + summary["ceilings"]})
        # Both: the candidate failed.
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=cand_crash", f"{BASE_TAG}=cand_crash")
        code, summary, _ = self.gate(label="both")
        self.assertEqual((code, summary["verdict"]), (1, "block"))


class Refusals(GateCase):
    def test_existing_label_refused(self):
        out_dir = self.data.path("gates", "g1")
        os.makedirs(out_dir)
        old = os.path.join(out_dir, "summary.json")
        write_json(old, {"verdict": "pass"})
        before = (os.stat(old).st_mtime_ns, read_bytes(old), os.listdir(out_dir))
        with self.assertRaisesRegex(HarnessError, "gate_exists"):
            gate.cmd_gate(self.args(label="g1"), self.clock, self.builder, self.machine)
        with contextlib.redirect_stderr(io.StringIO()) as err:
            code = perf_nightly.main(["gate", "--data-dir", self.data_dir, "--base", BASE_TAG, "--candidate", "HEAD",
                                      "--label", "g1"])
        self.assertEqual(code, 2)
        self.assertIn("gate_exists", err.getvalue())
        self.assertEqual((os.stat(old).st_mtime_ns, read_bytes(old), os.listdir(out_dir)), before)
        self.assertEqual((self.builds, self.launches()), ([], []))

    def test_a_gate_in_progress_refuses_a_second_one(self):
        with open(self.data.path("gate.lock"), "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(HarnessError, "gate_busy"):
                gate.cmd_gate(self.args(label="g1"), self.clock, self.builder, self.machine)
            with self.assertRaisesRegex(HarnessError, "gate_busy"):
                gate.cmd_gate_calibrate(self.args("gate-calibrate"), self.clock, self.builder, self.machine)
        self.assertFalse(os.path.exists(self.data.path("gates", "g1")))

    def test_a_label_and_a_budget_are_checked_before_anything_is_made(self):
        for label in ("../x", "", "a b", "-x", "a/b"):
            with self.subTest(label=label):
                args = self.args(label="g1")
                args.label = label
                with self.assertRaisesRegex(HarnessError, "label_invalid"):
                    gate.cmd_gate(args, self.clock, self.builder, self.machine)
        for budget in ("-1", "nan", "inf"):
            with self.subTest(budget=budget):
                with self.assertRaisesRegex(HarnessError, "budget_invalid"):
                    gate.cmd_gate(self.args("gate", "g1", "HEAD", "--busy-budget-min", budget), self.clock,
                                  self.builder, self.machine)
        self.assertFalse(os.path.exists(self.data.path("gates")))

    def test_source_mismatch_refused(self):
        with open(os.path.join(self.erp, "f.txt"), "w") as fh:
            fh.write("changed\n")
        code, summary, _ = self.gate(label="dirty")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertTrue(summary["reasons"][0].startswith("source_mismatch"), summary["reasons"])
        self.assertEqual((self.builds, self.launches(), summary["runs"]), ([], [], []))
        run_git("checkout", "--", "f.txt", cwd=self.erp)
        # Not at the commit of the manifest.
        with open(os.path.join(self.erp, "f.txt"), "w") as fh:
            fh.write("next\n")
        run_git("commit", "-q", "-am", "next", cwd=self.erp)
        code, summary, _ = self.gate(label="moved")
        self.assertEqual((code, summary["reasons"][0].split(":")[0]), (2, "source_mismatch"))
        self.assertEqual((self.builds, self.launches()), ([], []))

    def test_source_mismatch_is_not_raised_for_what_the_gate_does_not_read(self):
        with open(os.path.join(self.erp, "untracked.txt"), "w") as fh:
            fh.write("x\n")
        self.assertEqual(gate.check_source(self.data)["commit"], self.erp_commit)

    def test_a_source_without_its_config_or_corpus_is_refused(self):
        run_git("rm", "-q", "bsl-analyzer.toml", cwd=self.erp)
        run_git("commit", "-q", "-m", "drop the config", cwd=self.erp)
        self.write_manifest(commit=self.rev(self.erp))
        with self.assertRaisesRegex(HarnessError, "source_mismatch.*bsl-analyzer.toml"):
            gate.check_source(self.data)
        self.write_manifest(corpus_id="crm")
        with self.assertRaisesRegex(HarnessError, "manifest_invalid"):
            gate.check_source(self.data)

    def test_a_base_that_is_not_a_release_tag_is_incomplete(self):
        args = self.args("gate", "g1", "HEAD")
        args.base = "develop"
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = gate.cmd_gate(args, self.clock, self.builder, self.machine)
        summary = read_json(self.data.path("gates", "g1", "summary.json"))
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertTrue(summary["reasons"][0].startswith("base_invalid"), summary["reasons"])
        self.assertEqual(self.builds, [])

    def test_a_failed_build_or_an_unknown_candidate_is_incomplete_with_a_summary(self):
        def failing(ref, label):
            raise HarnessError("build_failed", "cargo exited 101, log: /x")

        code, summary, _ = self.gate(label="build", builder=failing)
        self.assertEqual((code, summary["verdict"], summary["reasons"]), (2, "incomplete",
                                                                           ["build_failed: cargo exited 101, log: /x"]))
        code, summary, _ = self.gate(label="unknown", candidate="no-such-commit")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertTrue(summary["reasons"][0].startswith("git_failed"), summary["reasons"])
        self.assertTrue(os.path.isfile(self.data.path("gates", "unknown", "report.md")))
        self.assertEqual(self.launches(), [])


class Candidate(GateCase):
    def test_candidate_commit_fetched_from_local_repo(self):
        # The build clone knows the repository as it was; the candidate is a later, never pushed commit.
        clone = self.data.path("build")
        run_git("clone", "-q", "--no-checkout", self.repo, clone, cwd=self.tmp)
        with open(os.path.join(self.repo, "f.txt"), "a") as fh:
            fh.write("later\n")
        run_git("commit", "-q", "-am", "later", cwd=self.repo)
        later = self.rev(self.repo)
        self.assertEqual(common.git("rev-parse", "--verify", "-q", f"{later}^{{commit}}", cwd=clone, check=False), "")
        built = []

        def builder(ref, label):
            built.append((ref, label))
            if ref == BASE_TAG:
                return self.base_path
            # What `build_ref` does: it can only build what its clone has.
            common.git("rev-parse", "--verify", f"{ref}^{{commit}}", cwd=clone)
            return self.fake_binary("rc", ref)

        code, summary, _ = self.gate("--ready-only", candidate=later, builder=builder)
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"), summary["reasons"])
        self.assertEqual(summary["candidate"], {"label": "rc", "sha": later})
        self.assertEqual(built, [(BASE_TAG, BASE_TAG), (later, "rc")])
        self.assertEqual(common.git("rev-parse", "--verify", f"{later}^{{commit}}", cwd=clone), later)

    def test_a_commit_the_clone_does_not_know_is_not_built_without_the_fetch(self):
        clone = self.data.path("build")
        run_git("clone", "-q", "--no-checkout", self.repo, clone, cwd=self.tmp)
        with open(os.path.join(self.repo, "f.txt"), "a") as fh:
            fh.write("later\n")
        run_git("commit", "-q", "-am", "later", cwd=self.repo)

        def builder(ref, label):
            if ref != BASE_TAG:
                common.git("rev-parse", "--verify", f"{ref}^{{commit}}", cwd=clone)
            return self.base_path

        with patch.object(gate, "git", lambda *a, **k: common.git(*a, **k) if a[0] != "fetch" else ""):
            code, summary, _ = self.gate("--ready-only", label="nofetch", candidate="HEAD", builder=builder)
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertTrue(summary["reasons"][0].startswith("git_failed"), summary["reasons"])

    def test_a_tag_candidate_keeps_its_name_as_the_label_and_a_commit_gets_rc(self):
        run_git("tag", "v0.4.1", cwd=self.repo)
        self.gate("--ready-only", candidate="v0.4.1", label="tag")
        self.gate("--ready-only", candidate=self.rev(self.repo)[:12], label="short")
        self.assertEqual(self.builds, [(BASE_TAG, BASE_TAG), (self.rev(self.repo), "v0.4.1"),
                                       (BASE_TAG, BASE_TAG), (self.rev(self.repo), "rc")])


    def test_the_default_builder_builds_both_refs_under_the_build_lock(self):
        calls = []

        def lock_held():
            with open(self.data.path("build.lock"), "w") as probe:
                try:
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
            return False

        def clone(data, remote=None):
            calls.append(("clone", lock_held()))

        def build_ref(data, ref, label=None):
            calls.append((ref, label, lock_held()))
            return (self.base_path if ref == BASE_TAG else self.cand_path), False

        with patch.object(perf_nightly, "build_clone", clone), patch.object(perf_nightly, "build_ref", build_ref):
            base, cand = gate.build_pair(self.data, BASE_TAG, "HEAD", None)
            calls.append(("after", lock_held()))
            self.assertEqual(gate.build_pair(self.data, BASE_TAG, None, None)[1], None)
            with self.assertRaisesRegex(HarnessError, "base_invalid"):
                gate.build_pair(self.data, "v0.4", "HEAD", None)
        head = self.rev(self.repo)
        self.assertEqual(calls[:5], [("clone", True), (BASE_TAG, None, True), (head, "rc", True), ("after", False),
                                     ("clone", True)])
        self.assertEqual((base["label"], cand["label"]), (BASE_TAG, CAND_LABEL))
        self.assertEqual(calls[5:], [(BASE_TAG, None, True)], "a calibration builds the base alone; a refused base nothing")


class CloudNoise(GateCase):
    def setUp(self):
        super().setUp()
        self.cloud_baseline = os.path.join(self.tmp, "baseline-vkcloud.json")
        write_json(self.cloud_baseline, read_json(self.baseline_path))

    def edit_cloud_baseline(self, edit) -> None:
        doc = read_json(self.cloud_baseline)
        edit(doc)
        write_json(self.cloud_baseline, doc)

    def record_row(self, summary: dict, metric: str) -> dict:
        return next(r for r in summary["record"]["rows"] if r["metric"] == metric)

    def script_values(self):
        def elapsed(run, call):
            multiplier = {"graph_resolve": 0.989, "diagnostics_workspace": 1.038}.get(call)
            if multiplier is not None:
                return 100.0 * multiplier if run.role == "c" else 100.0

        return {"elapsed": elapsed}

    def test_cloud_passes_without_a_calibration(self):
        os.remove(self.data.path("gate-noise.json"))
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"], summary["record"]["verdict"]), (0, "pass", "pass"),
                         summary["reasons"])
        self.assertIsNone(summary["noise"])
        self.assertEqual(len(summary["runs"]), 9)
        for key, delta in (("graph_resolve_s", -0.011), ("diagnostics_workspace_s", 0.038)):
            row = self.row(summary, key)
            self.assertAlmostEqual(row["delta"], delta)
            self.assertEqual((row["outcome"], row["limit"], row["noise"]), ("ok", 0.05, None))

    def test_cloud_ignores_stale_calibration_but_still_blocks_above_the_bar(self):
        self.write_noise(wall=0.067, decisive=0.077, fingerprints={})
        self.script.values["wall"] = candidate_slower(1.057)
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"], summary["reasons"]), (1, "block", ["block: graph_ready_s"]))
        self.assertEqual(self.decided(summary), {"ok", "block"})
        self.assertEqual(self.row(summary, "graph_ready_s")["limit"], 0.05)

    def test_cloud_blocks_work_over_the_bar_even_with_a_fresh_high_noise(self):
        self.write_noise(decisive=0.077)
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 105.1 if run.role == "c" else 100.0)
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"], summary["reasons"]), (1, "block", ["block: graph_resolve_s"]))
        self.assertEqual(self.row(summary, "graph_resolve_s")["limit"], 0.05)

    def test_home_calibration_still_makes_work_metrics_noisy(self):
        self.script.values["wall"] = candidate_slower(1.057)
        noise = self.write_noise(wall=0.067, decisive=0.077)
        noise["entries"]["erp/mcp-graph/cold/diagnostics_workspace_s"]["noise"] = 0.074
        write_json(self.data.path("gate-noise.json"), noise)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(summary["reasons"], ["noisy: graph_resolve_s", "noisy: diagnostics_workspace_s"])
        wall = self.row(summary, "graph_ready_s")
        self.assertEqual((wall["outcome"], wall["limit"]), ("noise", 0.067))

    def test_a_cloud_record_without_a_tolerance_judges_by_the_bar(self):
        self.edit_cloud_baseline(lambda doc: doc["metrics"]["graph_resolve_s"]["noise"].update(value=None))
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 17.8)
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"], summary["record"]["verdict"]), (0, "pass", "pass"),
                         summary["reasons"])
        row = self.record_row(summary, "graph_resolve_s")
        self.assertEqual((row["outcome"], row["noise"], row["limit_basis"]), ("ok", None, "bar_no_noise"))
        self.assertAlmostEqual(row["limit"], 17.8 * 1.05)
        self.assertEqual(summary["record_proposals"], [], "a record at the bar never counts as improved")

    def test_a_cloud_record_blocks_above_the_bar_its_missing_tolerance_leaves(self):
        def edit(doc):
            entry = doc["metrics"]["graph_resolve_s"]
            entry["value"] = 17.0
            entry["noise"]["value"] = None

        self.edit_cloud_baseline(edit)
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 18.0 if run.role == "c" else 17.8)
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"], summary["record"]["verdict"]), (1, "block", "block"),
                         summary["reasons"])
        row = self.record_row(summary, "graph_resolve_s")
        self.assertEqual(row["outcome"], "block")
        self.assertAlmostEqual(row["limit"], 17.0 * 1.05)
        self.assertIn("block: record:graph_resolve_s", summary["reasons"])

    def test_memory_base_without_a_tolerance_judges_by_the_bar(self):
        self.edit_cloud_baseline(lambda doc: doc["metrics"]["hwm_kb"]["noise"]["base_A_noise"].update(value=None))
        self.script.values["hwm_kb"] = lambda run: 5 << 20 if (run.role, run.series) == ("c", "A") else 4 << 20
        code, summary, _ = self.gate("--baseline", self.cloud_baseline, label="mem-block")
        memory = summary["memory_base"]
        self.assertEqual((memory["outcome"], memory["noise"]), ("block", None))
        self.assertAlmostEqual(memory["limit"], (4 << 20) * 1.05)
        self.assertEqual(summary["reasons"], ["block: memory_base"])
        self.assertNotIn("record_no_noise:hwm_A_kb", summary["reasons"])
        self.script.values["hwm_kb"] = lambda run: 4 << 20
        code, summary, _ = self.gate("--baseline", self.cloud_baseline, label="mem-ok")
        self.assertEqual((code, summary["verdict"]), (0, "pass"), summary["reasons"])
        self.assertEqual(summary["memory_base"]["outcome"], "ok")

    def test_a_malformed_tolerance_is_a_reason_on_cloud_and_home(self):
        broken = {"value": "wide", "source": "test", "created_at": "2026-10-29T00:00:00+00:00",
                  "profile": "#/profile", "statistic": "test"}

        def edit(doc):
            doc["metrics"]["graph_resolve_s"]["noise"] = dict(broken)
            doc["metrics"]["hwm_kb"]["noise"]["base_A_noise"] = dict(broken)

        self.edit_cloud_baseline(edit)
        self.script.values["elapsed"] = timed("graph_resolve", lambda run: 17.8)
        code, summary, _ = self.gate("--baseline", self.cloud_baseline)
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"), summary["reasons"])
        self.assertIn("record_no_noise:graph_resolve_s", summary["reasons"])
        self.assertIn("record_no_noise:hwm_A_kb", summary["reasons"])
        doc = read_json(self.baseline_path)
        doc["metrics"]["graph_resolve_s"]["noise"] = dict(broken)
        write_json(self.baseline_path, doc)
        code, summary, _ = self.gate(label="home")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"), summary["reasons"])
        self.assertIn("record_no_noise:graph_resolve_s", summary["reasons"])


class StaleNoise(GateCase):
    def test_stale_noise_refuses_before_build(self):
        fingerprint = self.fingerprint()

        def changed(key, value="other"):
            return {"fingerprints": {"erp": {**fingerprint, key: value}}}

        cases = {
            "no gate-noise.json": None,
            "cpu_model": changed("cpu_model"),
            "nproc": changed("nproc", 1),
            "gate_schema in the fingerprint": changed("gate_schema", 2),
            "gate_schema": {"gate_schema": 2},
            "harness_schema": {"harness_schema": 2},
            "source_commit": changed("source_commit", "0" * 40),
            "config_sha256": changed("config_sha256", "0" * 64),
            "no fingerprint": {"fingerprints": {}},
        }
        for index, (name, fields) in enumerate(cases.items()):
            with self.subTest(name=name):
                if fields is None:
                    os.remove(self.data.path("gate-noise.json"))
                else:
                    self.write_noise(**fields)
                code, summary, _ = self.gate(label=f"stale{index}")
                self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
                self.assertTrue(summary["reasons"][0].startswith("noise_stale"), (name, summary["reasons"]))
                self.assertNotEqual(summary["noise"]["status"], "current")
                self.assertEqual((self.builds, self.launches(), summary["runs"]), ([], [], []), name)

    def test_what_the_nightly_calibration_does_not_compare_is_not_stale(self):
        fingerprint = self.fingerprint()
        for key in ("kernel", "rustc", "mem_total"):
            with self.subTest(key=key):
                noise = self.write_noise(fingerprints={"erp": {**fingerprint, key: "another"}})
                self.assertNotEqual(fingerprint[key], noise["fingerprints"]["erp"][key])
                self.assertIsNone(gate.noise_stale(noise, fingerprint))
        self.assertIsNone(gate.noise_stale(self.write_noise(), fingerprint))

    def test_a_noise_the_gate_cannot_use_is_not_a_calibration(self):
        # A metric without a noise stops the verdict: `no_noise` in the rows, `incomplete` as the verdict.
        noise = self.write_noise()
        del noise["entries"]["erp/mcp-graph/cold/graph_resolve_s"]
        write_json(self.data.path("gate-noise.json"), noise)
        code, summary, _ = self.gate("--busy-budget-min", "60")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(self.row(summary, "graph_resolve_s")["outcome"], "no_noise")
        self.assertIn("no_noise: graph_resolve_s", summary["reasons"])


class ReadyOnly(GateCase):
    def test_ready_only_never_passes(self):
        code, summary, line = self.gate("--ready-only")
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"))
        self.assertTrue(line.startswith("gate=probe-ok "), line)
        self.assertEqual(self.roles(summary), "bcbcbc")
        self.assertEqual([r["metric"] for r in summary["rows"]], ["graph_ready_s", "graph_ready_cpu_s"])
        self.assertEqual((summary["answers"], summary["ceilings"]), (None, []))
        self.assertTrue(summary["protocol"]["ready_only"])
        calls = [(t["name"], t["arguments"].get("action")) for t in self.tools()]
        self.assertEqual(set(calls), {("diagnostics", "status"), ("graph", "status")})
        self.assertEqual(self.clock.sleeps, [], "no pause of the protocol after readiness")
        for run_dir in os.listdir(self.data.path("gates", "g1", "runs")):
            record = read_json(self.data.path("gates", "g1", "runs", run_dir, "r.json"))
            self.assertNotIn("graph_resolve_s", record["metrics"])
            self.assertNotIn("diagnostics_workspace_s", record["metrics"])
            self.assertFalse(os.path.exists(self.data.path("gates", "g1", "runs", run_dir, "answers")))

    def test_a_probe_can_still_block(self):
        self.script.values["wall"] = candidate_slower(1.5)
        code, summary, _ = self.gate("--ready-only")
        self.assertEqual((code, summary["verdict"]), (1, "block"))


class Controls(GateCase):
    def setUp(self):
        super().setUp()
        self.spawned, self.clients = [], []
        original_spawn = gate._spawn

        def spy_spawn(code, args, env):
            proc = original_spawn(code, args, env)
            self.spawned.append({"code": code, "args": list(args), "env": env, "proc": proc})
            return proc

        class SpyClient(scenarios.McpClient):
            def __init__(client, cmd, cwd, env, stderr, clock):
                super().__init__(cmd, cwd, env, stderr, clock)
                owner.clients.append({"cmd": list(cmd), "pid": client.proc.pid, "marker": env[procs.MARKER]})

        owner = self
        self.enterContext(patch.object(gate, "_spawn", spy_spawn))
        self.enterContext(patch.object(scenarios, "McpClient", SpyClient))

    def test_controls_take_effect(self):
        self.burn()
        self.delay()
        self.foreign()

    def burn(self):
        # The server itself is idle here, so what the candidate shows is what the burners burned.
        self.script.values["cpu"] = 0.0
        code, summary, _ = self.gate("--ready-only", "--control-burn-cpu-s", "0.3", label="burn")
        runs = {r["run"]: read_json(self.data.path("gates", "burn", "runs", r["run"], "r.json"))
                for r in summary["runs"]}
        for name, record in runs.items():
            if name.startswith("A-c"):
                self.assertGreaterEqual(record["metrics"]["graph_ready_cpu_s"], 0.3, name)
                self.assertEqual(record["controls"], {"control_burn_cpu_s": 0.3})
            else:
                self.assertEqual(record["metrics"]["graph_ready_cpu_s"], 0.0, name)
                self.assertIsNone(record["controls"], name)
        self.assertEqual(summary["controls"], {"control_burn_cpu_s": 0.3})
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"), "what the burners burn is shown and decides nothing")
        cpu = self.row(summary, "graph_ready_cpu_s")
        self.assertEqual(cpu["outcome"], "observation")
        self.assertGreaterEqual(cpu["candidate"]["value"], 0.3)
        self.assertEqual(self.row(summary, "graph_ready_s")["outcome"], "ok")
        burners = [s for s in self.spawned if s["code"] == gate.BURN_CODE]
        # max(4, ⌈0.3 / (0.5 · 100)⌉) burners per candidate run, each burning an equal share, carrying the run's marker.
        self.assertEqual(len(burners), 12)
        self.assertEqual({s["args"][0] for s in burners}, {0.3 / 4})
        markers = {c["marker"] for c in self.clients if c["cmd"][0] == self.cand_path}
        self.assertEqual({s["env"][procs.MARKER] for s in burners}, markers)
        self.assertTrue(all(s["proc"].poll() is not None for s in burners))
        self.assertEqual(gate.burn_count(0.3, {"entries": {}}), 4)
        noise = self.write_noise()
        self.assertEqual(gate.burn_count(100.0, noise), 4)
        self.assertEqual(gate.burn_count(1000.0, noise), 20)

    def delay(self):
        self.spawned.clear(), self.clients.clear()
        self.launches_before = len(self.launches())
        code, summary, _ = self.gate("--ready-only", "--control-start-delay-s", "1e-06", label="delay")
        self.assertEqual(summary["controls"], {"control_start_delay_s": 1e-06})
        launches = self.launches()[self.launches_before:]
        by_pid = {launch["pid"]: launch for launch in launches}
        self.assertEqual((len(launches), len(by_pid), len(self.clients)), (6, 6, 6),
                         "the wrapper becomes the server: one process per run")
        wrapped = [c for c in self.clients if c["cmd"][0] != self.base_path]
        self.assertEqual(len(wrapped), 3)
        for client in self.clients:
            if client in wrapped:
                self.assertEqual(client["cmd"][:5], [sys.executable, "-c", gate.DELAY_CODE, "1e-06", self.cand_path])
            else:
                self.assertEqual(client["cmd"][0], self.base_path)
            self.assertEqual(by_pid[client["pid"]]["argv"][:2], ["mcp", "serve"])
            self.assertEqual(by_pid[client["pid"]]["env"][procs.MARKER], client["marker"])
        for name in ("A-c1", "A-c2", "A-c3"):
            record = read_json(self.data.path("gates", "delay", "runs", name, "r.json"))
            self.assertEqual(record["controls"], {"control_start_delay_s": 1e-06})
        record = read_json(self.data.path("gates", "delay", "runs", "A-b1", "r.json"))
        self.assertIsNone(record["controls"])

    def foreign(self):
        self.spawned.clear(), self.clients.clear()
        alive = []
        machine = self.machine

        def busy_s():
            if self.script.stage == "ready":
                spinners = [s for s in self.spawned if s["code"] == gate.SPIN_CODE][-2:]
                tracked = procs.tracked(self.script.run_ids[-1])
                alive.append({"alive": [s["proc"].poll() is None for s in spinners],
                              "tracked": [s["proc"].pid in tracked for s in spinners], "server": len(tracked)})
            return ScriptedMachine.busy_s(machine)

        machine.busy_s = busy_s
        code, summary, _ = self.gate("--ready-only", "--control-foreign-burn", "2", label="foreign")
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"))
        self.assertEqual(summary["controls"], {"control_foreign_burn": 2})
        spinners = [s for s in self.spawned if s["code"] == gate.SPIN_CODE]
        self.assertEqual(len(spinners), 12, "two in every run, the base's too")
        self.assertTrue(all(procs.MARKER not in s["env"] for s in spinners))
        self.assertEqual(len(alive), 6)
        for window in alive:
            self.assertEqual(window["alive"], [True, True], "the load lives through the readiness window")
            self.assertEqual(window["tracked"], [False, False], "and is not in the tracked set of the run")
            self.assertGreaterEqual(window["server"], 1)
        self.assertTrue(all(s["proc"].poll() is not None for s in spinners), "none outlives its run")
        for name in ("A-b1", "A-c1"):
            record = read_json(self.data.path("gates", "foreign", "runs", name, "r.json"))
            self.assertEqual(record["controls"], {"control_foreign_burn": 2})


class Calibration(GateCase):
    def setUp(self):
        super().setUp()
        os.remove(self.data.path("gate-noise.json"))

    def test_calibrate_writes_gate_noise(self):
        # Five series whose medians of the readiness are 10, 11, 12, 13 and 14 s.
        self.script.values["wall"] = lambda run: [10.0, 11.0, 12.0, 13.0, 14.0][(len(self.script.runs) - 1) // 3]
        code, line = self.calibrate("--series", "5")
        self.assertEqual(code, 0, line)
        noise = read_json(self.data.path("gate-noise.json"))
        entries = noise["entries"]
        self.assertEqual(sorted(entries), sorted(f"erp/mcp-graph/cold/{k}" for k in
                                                 ("graph_ready_s", "graph_ready_cpu_s", "graph_resolve_s",
                                                  "diagnostics_workspace_s")))
        wall = entries["erp/mcp-graph/cold/graph_ready_s"]
        self.assertEqual(wall["medians"], [10.0, 11.0, 12.0, 13.0, 14.0])
        self.assertAlmostEqual(wall["noise"], (14 - 10) / 12)
        self.assertAlmostEqual(wall["noise"], 0.333, places=3)
        for key in ("graph_ready_cpu_s", "graph_resolve_s", "diagnostics_workspace_s"):
            self.assertEqual(entries[f"erp/mcp-graph/cold/{key}"]["noise"], 0.0)
        self.assertEqual((noise["schema"], noise["harness_schema"], noise["gate_schema"]),
                         (verdict.NOISE_SCHEMA, common.HARNESS_SCHEMA, gate.GATE_SCHEMA))
        self.assertEqual(noise["fingerprints"], {"erp": self.fingerprint()})
        self.assertEqual(noise["binary"], {"label": BASE_TAG, "sha": BASE_SHA,
                                           "sha256": perf_nightly.load_binary(self.base_path)["sha256"]})
        self.assertIn("nu.graph_ready_s=0.333", line)
        self.assertIn("written=true", line)
        self.assertFalse(os.path.exists(self.data.path("noise.json")), "the nightly calibration is not touched")
        root = self.data.path("gate-cal", f"{BASE_TAG}-{BASE_SHA[:12]}")
        for series in range(1, 6):
            for k in range(1, 4):
                record = read_json(os.path.join(root, f"s{series}", f"r{k}.json"))
                self.assertTrue(record["held"])
                self.assertEqual(record["metrics"]["graph_ready_s"], 9.0 + series)
        self.assertEqual(self.builds, [(BASE_TAG, BASE_TAG)])
        # A calibration this gate accepts as current.
        self.assertIsNone(gate.noise_stale(noise, self.fingerprint()))

    def test_fewer_than_five_series_are_refused(self):
        for series in ("0", "1", "4", "-3"):
            with self.subTest(series=series):
                with self.assertRaisesRegex(HarnessError, "series_invalid"):
                    gate.cmd_gate_calibrate(self.args("gate-calibrate", None, None, "--series", series), self.clock,
                                            self.builder, self.machine)
        self.assertEqual((self.builds, self.launches()), ([], []))
        self.assertFalse(os.path.exists(self.data.path("gate-noise.json")))

    def test_a_calibration_that_did_not_hold_is_not_written(self):
        stale = self.write_noise()
        before = read_bytes(self.data.path("gate-noise.json"))
        set_mode(*self.modes.split(","), f"{BASE_TAG}=cand_crash")
        code, line = self.calibrate()
        self.assertEqual(code, 2, line)
        self.assertIn("written=false", line)
        self.assertEqual(read_bytes(self.data.path("gate-noise.json")), before)
        self.assertEqual(stale["entries"], read_json(self.data.path("gate-noise.json"))["entries"])

    def test_a_series_cut_short_by_a_busy_machine_is_named(self):
        self.machine.quiet_of = lambda n: False
        code, line = self.calibrate()
        self.assertEqual(code, 2)
        self.assertIn("busy=s1,s2,s3,s4,s5", line)
        self.assertIn("written=false", line)
        self.assertFalse(os.path.exists(self.data.path("gate-noise.json")))

    def test_a_calibration_needs_the_source_of_the_manifest(self):
        with open(os.path.join(self.erp, "f.txt"), "w") as fh:
            fh.write("changed\n")
        with self.assertRaisesRegex(HarnessError, "source_mismatch"):
            self.calibrate()
        self.assertEqual(self.builds, [])


class Report(GateCase):
    wall_noise = 0.18

    def read(self, label):
        with open(self.data.path("gates", label, "report.md"), encoding="utf-8") as fh:
            return fh.read()

    def test_report_shows_wall_resolution(self):
        self.script.values["wall"] = candidate_slower(1.176)
        code, summary, _ = self.gate("--ready-only")
        report = self.read("g1")
        self.assertIn("решает от Δ > max(5 %, ν) = 18.0 % (ν = 18.0 %)", report)
        self.assertIn("| graph_ready_s | wall | 100.0 | 117.6 | +17.6% | 18.0% | 18.0% | - | noise |", report)
        self.assertIn("- вердикт: **probe-ok**", report)

    def test_the_limit_is_the_bar_when_the_noise_is_smaller(self):
        summary = {"verdict": "pass", "reasons": [], "base": {"label": "v", "sha": "s"},
                   "candidate": {"label": "c", "sha": "t"}, "controls": None, "noise": {"status": "current"},
                   "rows": [{"metric": "graph_ready_s", "kind": "wall", "base": {"state": "valid", "value": 1.0},
                             "candidate": {"state": "valid", "value": 1.0}, "delta": 0.0, "noise": 0.03,
                             "limit": 0.05, "outcome": "ok"}]}
        with tempfile.TemporaryDirectory(prefix="perf-nightly-test-") as tmp:
            gate.write_report(tmp, summary)
            with open(os.path.join(tmp, "report.md"), encoding="utf-8") as fh:
                report = fh.read()
        self.assertIn("решает от Δ > max(5 %, ν) = 5.0 % (ν = 3.0 %)", report)

    def test_the_report_of_a_full_gate_lists_every_table(self):
        self.script.values["wall"] = candidate_slower(1.5)
        set_mode(*self.modes.split(","), f"{CAND_LABEL}=sweep_extra_code")
        code, summary, _ = self.gate()
        report = self.read("g1")
        for heading in ("## Прошлый релиз", "## Рекорд", "## Память A/A", "## Предложения рекорда", "## Потолки", "## Ответы",
                        "## Новые коды", "## Исчезнувшие коды", "## Изменённые коды", "## Прогоны"):
            self.assertIn(heading, report)
        self.assertIn("- вердикт: **block**", report)
        self.assertNotIn("answers_differ", report)
        self.assertIn("| A-c1 | candidate | A | true | - | 0.000 |", report)


class Machine(unittest.TestCase):
    def test_the_fingerprint_names_what_decides_comparability(self):
        with tempfile.TemporaryDirectory(prefix="perf-nightly-test-") as root:
            with open(os.path.join(root, "cpuinfo"), "w") as fh:
                fh.write("processor\t: 0\nmodel name\t: Test CPU 9000\n")
            with open(os.path.join(root, "meminfo"), "w") as fh:
                fh.write(f"MemTotal:       {63 << 20} kB\nMemAvailable:   1 kB\n")
            completed = type("Done", (), {"stdout": "rustc 1.99.0\n"})()
            with patch.object(gate.subprocess, "run", return_value=completed):
                print_ = gate.Machine(root).fingerprint()
        self.assertEqual(print_, {"cpu_model": "Test CPU 9000", "nproc": len(os.sched_getaffinity(0)),
                                  "mem_total": "63 GiB", "kernel": os.uname().release, "rustc": "rustc 1.99.0"})
        self.assertEqual(sorted(MACHINE), sorted(print_))


class DataDir(unittest.TestCase):
    def test_data_dir_in_repo_refused(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        with tempfile.TemporaryDirectory(prefix="perf-nightly-test-") as tmp:
            repo = os.path.join(tmp, "harness-repo")
            harness = os.path.join(repo, "scripts", "perf-nightly")
            os.makedirs(harness)
            inside = os.path.join(harness, "no-such-data")
            with patch.dict(os.environ, env, clear=True):
                run_git("init", "-q", cwd=repo)
                with patch.object(common, "HERE", harness), contextlib.redirect_stderr(io.StringIO()) as err:
                    gate_code = perf_nightly.main(["gate", "--data-dir", inside, "--base", BASE_TAG, "--candidate",
                                                   "HEAD", "--label", "g1"])
                    calibrate_code = perf_nightly.main(["gate-calibrate", "--data-dir", inside, "--base", BASE_TAG])
            self.assertEqual((gate_code, calibrate_code), (2, 2))
            self.assertEqual(err.getvalue().count("data_dir_in_repo"), 2)
            self.assertFalse(os.path.exists(inside), "nothing was made in the work tree")


class CommandLine(unittest.TestCase):
    def test_the_commands_take_the_flags_of_the_plan(self):
        args = perf_nightly.parser().parse_args(
            ["gate", "--data-dir", "/d", "--base", "v0.4.1", "--candidate", "abc", "--label", "x", "--ready-only",
             "--busy-budget-min", "5", "--control-burn-cpu-s", "1.5", "--control-start-delay-s", "7",
             "--control-foreign-burn", "8"])
        self.assertEqual((args.ready_only, args.busy_budget_min, args.control_burn_cpu_s,
                          args.control_start_delay_s, args.control_foreign_burn),
                         (True, 5.0, 1.5, 7.0, 8))
        args = perf_nightly.parser().parse_args(["gate", "--data-dir", "/d", "--base", "v0.4.1", "--candidate", "a",
                                                 "--label", "x"])
        self.assertEqual((args.ready_only, args.busy_budget_min, args.control_burn_cpu_s,
                          args.control_start_delay_s, args.control_foreign_burn), (False, None, None, None, None))
        args = perf_nightly.parser().parse_args(["gate-calibrate", "--data-dir", "/d", "--base", "v0.4.1"])
        self.assertIsNone(args.series)
        args = perf_nightly.parser().parse_args(["gate-calibrate", "--data-dir", "/d", "--base", "v0.4.1",
                                                 "--series", "6"])
        self.assertEqual(args.series, 6)

    def test_the_commands_are_dispatched_to_the_gate(self):
        clock = FakeClock()
        calls = []
        with patch.object(gate, "cmd_gate", lambda *a: calls.append(("gate", a)) or 0), \
                patch.object(gate, "cmd_gate_calibrate", lambda *a: calls.append(("calibrate", a)) or 0):
            self.assertEqual(perf_nightly.cmd_gate("a", clock), 0)
            self.assertEqual(perf_nightly.cmd_gate_calibrate("b", clock), 0)
        self.assertEqual(calls, [("gate", ("a", clock)), ("calibrate", ("b", clock))])


def _at(phase, cores=3.0, attempt=None, series=None):
    def rate(run, name):
        if name != phase:
            return 0.0
        if attempt is not None and run.attempt != attempt:
            return 0.0
        if series is not None and run.series != series:
            return 0.0
        return cores
    return rate


class LoadWindows(GateCase):
    """Full-run load windows (plan perf-gate-0-4-7, И1–И5, И7, И8). Counters are
    scripted; nothing here waits on the machine."""

    def record_of(self, launch):
        return read_json(os.path.join(launch["dir"], "r.json"))

    def run_until_busy(self, series="A", role="base", ready_only=False):
        binary = perf_nightly.load_binary(self.base_path if role == "base" else self.cand_path)
        runner = self.runner(0)
        self._load_n = getattr(self, "_load_n", 0) + 1
        tag = "b" if role == "base" else "c"
        self.run_dir = os.path.join(self.tmp, "load", f"{series}-{tag}{self._load_n}")
        with self.assertRaises(gate.MachineBusy):
            runner.run(self.run_dir, binary, role, series, 1, ready_only, {})
        self.assertEqual(runner.launches[0]["reason"], "foreign_load")
        return runner.launches[0], self.record_of(runner.launches[0])

    def test_a_clean_run_keeps_its_metrics_and_is_not_contaminated(self):
        record = self.one_run("A", "candidate")
        self.assertTrue(record["held"], record["errors"])
        metrics = record["metrics"]
        self.assertEqual({k: metrics[k] for k in ("graph_ready_s", "graph_ready_cpu_s", "foreign_cores",
                                                   "graph_resolve_s", "metadata_tree_s", "metadata_subsystem_s",
                                                   "graph_neighbors_s", "diagnostics_workspace_s", "hwm_kb")},
                         {"graph_ready_s": 100.0, "graph_ready_cpu_s": 40.0, "foreign_cores": 0.0,
                          "graph_resolve_s": 17.8, "metadata_tree_s": 0.02, "metadata_subsystem_s": 0.03,
                          "graph_neighbors_s": 0.01, "diagnostics_workspace_s": 22.1, "hwm_kb": 4 << 20})
        self.assertFalse(record["load_contaminated"])
        ready = record["load_windows"][0]
        self.assertEqual(ready["name"], "graph_ready")
        self.assertEqual(ready["start_s"], 0.0)
        self.assertGreater(ready["samples"], 0)
        self.assertEqual(ready["foreign_cores_mean"], 0.0)
        self.assertFalse(ready["contaminated"])
        # A call the virtual clock does not advance has no rate, and that is not a measured zero.
        quiet = next(w for w in record["load_windows"] if w["name"] == "symbol_info_1")
        self.assertIsNone(quiet["foreign_cores_mean"])
        self.assertNotEqual(quiet["foreign_cores_mean"], 0.0)

    def test_ready_only_checks_readiness_and_finish_and_invents_no_calls(self):
        record = self.one_run("A", ready_only=True)
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual([w["name"] for w in record["load_windows"]], ["graph_ready", "finish"])
        self.assertFalse(record["load_contaminated"])
        self.assertNotIn("graph_resolve_s", record["metrics"])

    def test_two_cores_pass_and_a_bit_more_discards_the_attempt(self):
        self.script.values["foreign"] = 2.0
        record = self.one_run("A", ready_only=True)
        self.assertTrue(record["held"], record["errors"])
        self.assertEqual(record["metrics"]["foreign_cores"], 2.0)
        self.assertFalse(record["load_contaminated"])
        self.assertEqual(record["load_windows"][0]["foreign_cores_mean"], 2.0)
        self.script.values["foreign"] = 2.01
        launch, rejected = self.run_until_busy(ready_only=True)
        self.assertEqual(rejected["metrics"]["foreign_cores"], 2.01)
        self.assertTrue(rejected["load_windows"][0]["contaminated"])
        self.assertEqual(launch["load_contaminated"], True)

    def test_load_in_any_measured_stretch_discards_the_whole_attempt(self):
        clean_a = self.one_run("A")
        clean_b = self.one_run("B", "candidate")
        self.assertTrue(clean_a["held"] and clean_b["held"])
        real_stop = scenarios.stop_mcp

        def stop_and_advance(ctx, runs, sampler):
            self.clock.advance(1.0)
            return real_stop(ctx, runs, sampler)

        self.enterContext(patch.object(scenarios, "stop_mcp", stop_and_advance))
        segments = (("graph_ready", "A", "base"), ("graph_resolve", "A", "base"),
                    ("diagnostics_workspace", "A", "base"), ("symbol_info_1", "A", "base"),
                    ("between_calls", "A", "base"), ("finish", "A", "base"),
                    ("references_1", "B", "candidate"), ("references_2_same", "B", "candidate"),
                    ("references_3_other", "B", "candidate"))
        for phase, series, role in segments:
            with self.subTest(phase=phase):
                self.script.values.pop("window_foreign", None)
                if phase == "graph_ready":
                    self.script.values["foreign"] = 3.0
                else:
                    self.script.values["foreign"] = 0.0
                    self.script.values["window_foreign"] = _at(phase)
                _, record = self.run_until_busy(series, role, ready_only=phase == "finish")
                self.assertTrue(record["load_contaminated"], record["load_windows"])
                hit = next(w for w in record["load_windows"] if w["name"] == phase and w["contaminated"])
                self.assertGreater(hit["foreign_cores_max"] or hit["foreign_cores_mean"], verdict.GATE_FOREIGN_CORES)

    def test_a_short_call_between_ticks_still_has_boundary_probes(self):
        self.script.values["call_wall"] = lambda run, call: gate.LOAD_MIN_WINDOW_S if call is None else None
        self.script.values["window_foreign"] = _at("symbol_info_1")
        _, record = self.run_until_busy()
        window = next(w for w in record["load_windows"] if w["name"] == "symbol_info_1")
        self.assertGreaterEqual(window["samples"], 1)
        self.assertGreater(window["end_s"], window["start_s"])
        self.assertTrue(window["contaminated"])
        self.assertLess(window["end_s"] - window["start_s"], procs.SAMPLE_INTERVAL_S)

    def test_foreign_load_on_fast_path_ceiling_is_retried(self):
        self.script.values["elapsed"] = timed("graph_neighbors", lambda run: 0.6 if run.attempt == 1 else 0.01)
        self.script.values["window_foreign"] = _at("graph_neighbors", cores=8.0, attempt=1)
        code, summary, _ = self.gate(label="neighbors-retry")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(self.row(summary, "graph_neighbors_s")["outcome"], "ok")
        self.assertTrue(any(r["run"].endswith(".2") for r in summary["runs"]))

    def test_a_sub_tick_gap_or_fast_teardown_does_not_contaminate(self):
        # 3 ms between_calls gap and 0.2 s finish teardown stay below `/proc/stat`
        # tick resolution (`LOAD_MIN_WINDOW_S`) and do not reject a quiet run.
        real_stop = scenarios.stop_mcp

        def short_stop(ctx, runs, sampler):
            self.clock.advance(0.2)
            return real_stop(ctx, runs, sampler)

        self.enterContext(patch.object(scenarios, "stop_mcp", short_stop))
        self.script.values["window_foreign"] = _at("finish", cores=3.5)
        record = self.one_run("A", ready_only=True)
        self.assertTrue(record["held"], record["errors"])
        self.assertFalse(record["load_contaminated"])
        finish = next(w for w in record["load_windows"] if w["name"] == "finish")
        self.assertFalse(finish["contaminated"])
        self.assertIsNone(finish["foreign_cores_mean"])
        self.assertIsNone(finish["foreign_cores_max"])

    def test_one_late_spike_is_redone_and_its_numbers_do_not_decide(self):
        self.script.values["elapsed"] = lambda run, name: 80.0 if name == "references_3_other" and run.attempt == 1 \
            else None
        self.script.values["window_foreign"] = _at("references_3_other", attempt=1)
        code, summary, _ = self.gate()
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        discarded = next(r for r in summary["runs"] if r["run"] == "B-c1")
        redone = next(r for r in summary["runs"] if r["run"] == "B-c1.2")
        self.assertEqual((discarded["held"], discarded["reason"], discarded["k"]), (False, "foreign_load", 1))
        self.assertEqual((redone["held"], redone["k"]), (True, 1))
        self.assertGreater(summary["busy_spent_s"], 0)
        self.assertEqual(self.row(summary, "references_3_other_s")["outcome"], "ok")
        self.assertEqual(self.row(summary, "references_3_other_s")["candidate"]["value"], 50.3)
        self.assertEqual(summary["answers"]["outcome"], "ok")
        stale = self.record_of(discarded)
        self.assertEqual(stale["metrics"]["references_3_other_s"], 80.0)
        self.assertTrue(stale["load_contaminated"])
        self.assertNotEqual(stale["metrics"]["references_3_other_s"],
                            self.record_of(redone)["metrics"]["references_3_other_s"])
        with open(self.data.path("gates", "g1", "report.md"), encoding="utf-8") as fh:
            report = fh.read()
        self.assertIn("| прогон | окно | начало–конец, с | интервалы | среднее, ядра | максимум, ядра | загрязнено |",
                      report)
        self.assertIn("| B-c1 | references_3_other |", report)
        self.assertIn("| B-c1.2 |", report)
        self.assertIn("| B-c1 | candidate | B | false | foreign_load |", report)

    def test_a_budget_spent_on_late_load_stays_incomplete_and_does_not_block(self):
        self.script.values["elapsed"] = lambda run, name: 80.0 if name == "references_3_other" else None
        self.script.values["window_foreign"] = _at("symbol_info_1")
        code, summary, _ = self.gate("--busy-budget-min", "0", label="all")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(summary["reasons"][0], "machine_busy")
        self.assertFalse(any(r.startswith("block") for r in summary["reasons"]))
        self.assertEqual(summary["record_proposals"], [])
        self.assertTrue(all(r["outcome"] != "block" for r in summary["ceilings"]))
        # Series B after a clean A: the late references never become a ceiling block.
        self.script.values["window_foreign"] = _at("references_3_other", series="B")
        code, summary, _ = self.gate("--busy-budget-min", "0", label="b-only")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertTrue(any(r["held"] and r["series"] == "A" for r in summary["runs"]))
        self.assertFalse(any(r["outcome"] == "block" and r["metric"].startswith("references")
                             for r in summary["ceilings"]))
        self.assertEqual(summary["record_proposals"], [])
        # The same high references without contamination are a real block.
        self.script.values.pop("window_foreign")
        code, summary, _ = self.gate(label="clean-block")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertEqual(self.row(summary, "references_3_other_s")["outcome"], "block")
        # A real block found before the machine gets busy keeps its priority.
        self.script.values["wall"] = candidate_slower(1.5)
        self.script.values["window_foreign"] = _at("references_1", series="B")
        code, summary, _ = self.gate("--busy-budget-min", "0", label="block-stands")
        self.assertEqual((code, summary["verdict"]), (1, "block"))
        self.assertIn("block: graph_ready_s", summary["reasons"])

    def test_a_failure_is_not_hidden_by_load(self):
        set_mode("sweep_answers", "refs_tool")
        plain = self.one_run("A")
        self.script.values["window_foreign"] = _at("graph_resolve")
        dirty = self.one_run("A")
        self.assertEqual(plain["reason"], dirty["reason"])
        self.assertEqual(dirty["reason"], "call_failed")
        self.assertFalse(plain["load_contaminated"])
        self.assertTrue(dirty["load_contaminated"])
        self.assertTrue(any(e.startswith("foreign_load:") for e in dirty["errors"]))

        current = scenarios.McpRun.tool

        def boom(mcp_run, name, arguments, timeout=scenarios.CALL_TIMEOUT_S):
            if name == "symbol_info" and arguments.get("symbol") == S1 and not mcp_run.__dict__.get("_boom"):
                mcp_run._boom = True
                mcp_run.ctx.clock.advance(1.0)
                raise scenarios.NotHeld("server_failed", "connection closed during tools/call")
            return current(mcp_run, name, arguments, timeout)

        self.enterContext(patch.object(scenarios.McpRun, "tool", boom))
        self.script.values.pop("window_foreign", None)
        set_mode(*self.modes.split(","))
        quiet = self.one_run("A")
        self.script.values["window_foreign"] = _at("symbol_info_1")
        loaded = self.one_run("A")
        self.assertEqual((quiet["reason"], loaded["reason"]), ("server_failed", "server_failed"))
        self.assertFalse(quiet["load_contaminated"])
        self.assertTrue(loaded["load_contaminated"])
        self.assertTrue(any(e.startswith("foreign_load:") for e in loaded["errors"]))

    def test_stop_incomplete_keeps_its_reason_when_the_finish_is_dirty(self):
        real_stop = procs.stop
        real_mcp = scenarios.stop_mcp

        def left_behind(*args, **kwargs):
            report = real_stop(*args, **kwargs)
            report["left"] = [1]
            return report

        def advance(ctx, runs, sampler):
            self.clock.advance(1.0)
            return real_mcp(ctx, runs, sampler)

        self.enterContext(patch.object(procs, "stop", left_behind))
        self.enterContext(patch.object(scenarios, "stop_mcp", advance))
        quiet = self.one_run("A", ready_only=True)
        self.script.values["window_foreign"] = _at("finish")
        loaded = self.one_run("A", ready_only=True)
        self.assertEqual((quiet["reason"], loaded["reason"]), ("stop_incomplete", "stop_incomplete"))
        self.assertFalse(quiet["load_contaminated"])
        self.assertTrue(loaded["load_contaminated"])
        self.assertTrue(any(e.startswith("foreign_load:") for e in loaded["errors"]))

    def test_artifacts_show_the_windows_and_an_old_summary_is_not_declared_clean(self):
        clean = self.one_run("A")
        self.script.values["window_foreign"] = _at("symbol_info_1", attempt=1)
        runner = self.runner()
        binary = perf_nightly.load_binary(self.base_path)
        self.run_dir = os.path.join(self.tmp, "art", "A-b1")
        held = runner.run(self.run_dir, binary, "base", "A", 1, False, {})
        self.assertTrue(held["held"])
        self.assertEqual([os.path.basename(launch["dir"]) for launch in runner.launches], ["A-b1", "A-b1.2"])
        rejected = self.record_of(runner.launches[0])
        self.assertTrue(rejected["load_contaminated"])
        self.assertFalse(held["load_contaminated"])
        pauses = [w for w in clean["load_windows"] if w["name"] == "between_calls"]
        self.assertGreaterEqual(len(pauses), 2)
        self.assertNotEqual(pauses[0]["start_s"], pauses[1]["start_s"])
        ready = self.one_run("A", ready_only=True)
        self.assertEqual([w["name"] for w in ready["load_windows"]], ["graph_ready", "finish"])

        machine = self.machine
        real_busy = type(machine).busy_s

        def fail_the_call():
            if getattr(machine, "phase", None) == "diagnostics_file":
                raise OSError("stat unreadable")
            return real_busy(machine)

        machine.busy_s = fail_the_call
        broken = self.one_run("A")
        self.assertEqual(broken["reason"], "server_failed")
        opened = next(w for w in broken["load_windows"] if w["name"] == "diagnostics_file")
        self.assertIsNone(opened["foreign_cores_mean"])
        self.assertIsNone(opened["foreign_cores_max"])
        self.assertNotEqual(opened["foreign_cores_mean"], 0)

        source = gate.check_source(self.data)
        traced = gate.Runner(self.clock, self.machine, source, self.fingerprint(), 60.0, trace=True)
        self.run_dir = os.path.join(self.tmp, "art", "A-b2")
        # The broken busy reader would fail this run too; put the machine back.
        machine.busy_s = real_busy.__get__(machine, type(machine))
        on = traced.run(self.run_dir, binary, "base", "A", 1, True, {})
        off = self.one_run("A", ready_only=True)
        self.assertIn("load_windows", on)
        self.assertIn("load_windows", off)
        self.assertIn("resource_trace", on)
        self.assertNotIn("resource_trace", off)

        summary = {"verdict": "pass", "reasons": [], "base": {"label": "v", "sha": "s"},
                   "candidate": {"label": "c", "sha": "t"}, "controls": None, "noise": {"status": "current"},
                   "rows": [], "runs": [{"run": "A-b1", "role": "base", "series": "A", "held": True,
                                          "reason": None, "foreign_cores": 1.2}]}
        with tempfile.TemporaryDirectory(prefix="perf-nightly-test-") as tmp:
            gate.write_report(tmp, summary)
            with open(os.path.join(tmp, "report.md"), encoding="utf-8") as fh:
                report = fh.read()
        self.assertIn("контроль только до готовности", report)
        self.assertIn("| A-b1 | - | - | - | контроль только до готовности | - | - |", report)
        self.assertNotIn("| A-b1 | graph_ready | 0.000", report)


class LoadConfirmation(GateCase):
    """И5: a contaminated confirming round uses the same retry and the same budget."""

    wall_noise = 0.18

    def wall(self, first, second):
        return lambda run: 100.0 if run.role == "b" else (first if run.n <= 3 else second) if run.series == "A" \
            else 100.0

    def test_a_dirty_confirmation_is_retried_and_an_unfinished_one_proposes_nothing(self):
        self.script.values["wall"] = self.wall(120.0, 119.0)
        # Only the first attempt of the confirming round's first base run is dirty: n is 4 there.
        self.script.values["window_foreign"] = lambda run, phase: 3.0 if phase == "symbol_info_1" and \
            run.n == 4 and run.attempt == 1 and run.role == "b" else 0.0
        _, summary, _ = self.gate(label="retried")
        self.assertEqual(summary["record_confirmation"], {"requested": True, "triggers": ["wall"],
                                                         "complete": True})
        self.assertEqual(summary["record_proposals"], [])
        self.assertEqual([r["run"] for r in summary["runs"] if r["held"] and r["series"] == "A"
                          and r["role"] == "base" and r["run"].startswith("A-b")],
                         ["A-b1", "A-b2", "A-b3", "A-b4.2", "A-b5", "A-b6"])
        self.assertEqual(gate.RUNS, 3)
        self.assertEqual(next(r["k"] for r in summary["runs"] if r["run"] == "A-b4.2"), 1)

        self.script.values["window_foreign"] = lambda run, phase: 3.0 if phase == "symbol_info_1" and run.n >= 4 \
            else 0.0
        code, summary, _ = self.gate("--busy-budget-min", "0", label="spent")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertEqual(summary["record_confirmation"]["complete"], False)
        self.assertEqual(summary["record_proposals"], [])
        self.assertEqual(summary["reasons"][0], "machine_busy")


if __name__ == "__main__":
    unittest.main()
