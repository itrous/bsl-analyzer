"""Cloud extras: doc3 and crm after the ERP gate on the same candidate.

The ERP branch is untouched without `--cloud-extras`: the same call without the
flag is the regression reference. Small corpora are synthetic, their records
live next to `gate.py` in an isolated temporary directory.
"""

import json
import os
import unittest
from unittest.mock import patch

from helpers import run_git

import corpus
import gate
import verdict
from common import read_json, write_json
from gate_fixtures import CAND_SHA, GateCase

DOC3_CONFIG = '# private doc3 config SECRET-DOC3-CONFIG\n[source]\nroot = "src/cf"\n'
CRM_CONFIG = '# private crm config SECRET-CRM-CONFIG\n[source]\nroot = "src/cf"\n'
SMALL_VALUES = {"graph_ready_s": 100.0, "graph_resolve_s": 17.8, "diagnostics_workspace_s": 22.1,
                "graph_ready_cpu_s": 40.0, "hwm_kb": 4 << 20}
SMALL_KEYS = tuple(SMALL_VALUES)


def read_text(path):
    with open(path, encoding="utf-8") as fh:
        return fh.read()


def read_bytes(path):
    with open(path, "rb") as fh:
        return fh.read()


class CloudCase(GateCase):
    """GateCase with the three-corpus manifest and isolated small records."""

    def setUp(self):
        super().setUp()
        self.cloud_dir = os.path.join(self.tmp, "cloud-baselines")
        os.makedirs(self.cloud_dir)
        self.enterContext(patch.object(gate, "HERE", self.cloud_dir))
        self.doc3 = self.make_repo(os.path.join(self.tmp, "doc3"), "doc3")
        with open(os.path.join(self.doc3, "Модуль.bsl"), "w", encoding="utf-8") as fh:
            fh.write("// SECRET-DOC3-SOURCE\n")
        with open(os.path.join(self.doc3, "Общий модуль.bsl"), "w", encoding="utf-8") as fh:
            fh.write("// SECRET-DOC3-SPACED-SOURCE\n")
        run_git("add", "-A", cwd=self.doc3)
        run_git("commit", "-q", "-m", "source", cwd=self.doc3)
        self.doc3_commit = self.rev(self.doc3)
        self.doc3_config = os.path.join(self.tmp, "doc3.toml")
        with open(self.doc3_config, "w", encoding="utf-8") as fh:
            fh.write(DOC3_CONFIG)
        self.crm = self.make_repo(os.path.join(self.tmp, "crm"), "crm", CRM_CONFIG)
        self.crm_commit = self.rev(self.crm)
        self.write_three_manifest()
        self.baseline_path = os.path.join(self.tmp, "baseline-vkcloud.json")
        self.write_baseline()

    def write_three_manifest(self, doc3_config=True, doc3_repo=None, doc3_commit=None):
        help_path = os.path.join(self.tmp, "help.json")
        entries = [
            {"id": "erp", "label": "ERP", "source_repo": self.erp, "commit": self.erp_commit, "mode": "full"},
            {"id": "doc3", "label": "Документооборот", "source_repo": doc3_repo or self.doc3,
             "commit": doc3_commit or self.doc3_commit, "mode": "full"},
            {"id": "crm", "label": "ЦРМ", "source_repo": self.crm, "commit": self.crm_commit, "mode": "full"},
        ]
        if doc3_config:
            entries[1]["config"] = self.doc3_config
        lines = [f'[platform_help]\nsource = "external"\npath = "{help_path}"\n']
        for entry in entries:
            lines.append("[[corpus]]")
            lines.extend(f"{key} = {json.dumps(value)}" for key, value in entry.items())
            lines.append("")
        with open(self.data.path("corpora.toml"), "w", encoding="utf-8") as fh:
            fh.write("\n".join(lines))

    # -- records --------------------------------------------------------------------

    def baseline_file(self, corpus_id):
        return os.path.join(self.cloud_dir, f"baseline-vkcloud-{corpus_id}.json")

    def small_profile(self, corpus_id):
        manifest = corpus.load_manifest(self.data.path("corpora.toml"))
        meta = corpus.make_snapshot(self.data, manifest, corpus_id)
        source = {"id": corpus_id, "root": self.data.snapshot(corpus_id), "commit": meta["commit"],
                  "config_sha256": meta["variants"]["builtin"]["config_sha256"]}
        return gate.fingerprint(self.machine, source)

    def small_protocol(self, corpus_id):
        return dict(gate.measured_protocol(), corpus=corpus_id, series="A", role="candidate",
                    mode="full", variant="builtin")

    def small_doc(self, corpus_id, values=None):
        profile = self.small_profile(corpus_id)
        profile = {key: value for key, value in profile.items()}
        values = {**SMALL_VALUES, **(values or {})}
        metrics = {}
        for key in SMALL_KEYS:
            metrics[key] = {
                "value": values[key], "unit": verdict.GATE_RECORD[key][0],
                "aggregate": verdict.GATE_RECORD[key][1], "record_sha": CAND_SHA,
                "measured_at": "2026-12-13T00:00:00+00:00",
                "evidence": {"kind": "initial", "summary": "remote/label/summary.json",
                             "role": "candidate", "series": "A",
                             "runs": [f"{corpus_id}/A-c1", f"{corpus_id}/A-c2", f"{corpus_id}/A-c3"],
                             "confirmation": None},
            }
        return {"schema": 1, "profile": profile, "protocol": self.small_protocol(corpus_id),
                "metrics": metrics}

    def write_small_baseline(self, corpus_id, values=None):
        doc = self.small_doc(corpus_id, values)
        write_json(self.baseline_file(corpus_id), doc)
        return doc

    def reset_world(self, label):
        gate_dir = self.data.path("gates", label)
        if os.path.isdir(gate_dir):
            import shutil
            shutil.rmtree(gate_dir)
        self.clock.t = 0.0
        self.script.stage = "idle"
        self.script.current = None
        self.script.runs.clear()
        self.script.run_ids.clear()
        self.machine.total = 1000.0
        self.machine.quiet_calls = 0

    def extra(self, summary, corpus_id):
        return summary["extra_corpora"][corpus_id]

    def row_of(self, summary, corpus_id, metric):
        return next(row for row in self.extra(summary, corpus_id)["rows"] if row["metric"] == metric)


class OptIn(CloudCase):
    def test_the_same_call_without_the_flag_has_no_extension(self):
        code, plain, _ = self.gate(label="cmp")
        self.assertEqual(code, 0)
        self.assertNotIn("extra_corpora", plain)
        self.assertNotIn("erp_verdict", plain)
        plain_report = read_text(self.data.path("gates", "cmp", "report.md"))
        self.assertNotIn("Облачное дополнение", plain_report)
        # Even when small baseline files are present next to gate.py, omitting
        # the flag still runs only the ERP gate with the same output.
        self.write_small_baseline("doc3")
        self.write_small_baseline("crm")
        self.reset_world("cmp")
        code, plain_with_files, _ = self.gate(label="cmp")
        self.assertEqual(code, 0)
        self.assertNotIn("extra_corpora", plain_with_files)
        self.assertNotIn("erp_verdict", plain_with_files)
        for key in ("verdict", "reasons", "counts", "rows", "ceilings", "answers", "runs",
                    "busy_spent_s", "record", "memory_base", "record_proposals", "record_confirmation",
                    "protocol", "base", "candidate", "noise", "controls"):
            self.assertEqual(plain_with_files[key], plain[key], key)
        os.unlink(self.baseline_file("doc3"))
        os.unlink(self.baseline_file("crm"))
        self.reset_world("cmp")
        code, with_extras, _ = self.gate("--cloud-extras", label="cmp")
        self.assertEqual(code, 0)
        self.assertEqual(self.extra(with_extras, "doc3")["verdict"], "initial")
        self.assertEqual(self.extra(with_extras, "crm")["verdict"], "initial")
        self.assertEqual(with_extras["erp_verdict"], plain["verdict"])
        for key in ("verdict", "reasons", "counts", "rows", "ceilings", "answers", "runs",
                    "busy_spent_s", "record", "memory_base", "record_proposals", "record_confirmation",
                    "protocol", "base", "candidate", "noise", "controls"):
            self.assertEqual(with_extras[key], plain[key], key)
        with open(self.data.path("gates", "cmp", "report.md"), encoding="utf-8") as fh:
            report = fh.read()
        self.assertIn("## Облачное дополнение: doc3 и crm", report)

    def test_home_baseline_ready_only_controls_and_gate_calibrate_skip_the_extension(self):
        home = os.path.join(self.tmp, "baseline.json")
        self.baseline_path = home
        self.write_baseline()
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual(code, 0)
        self.assertNotIn("extra_corpora", summary)
        self.assertNotIn("erp_verdict", summary)
        self.assertFalse(os.path.exists(self.data.path("gates", "g1", "runs", "doc3")))
        with open(self.data.path("gates", "g1", "report.md"), encoding="utf-8") as fh:
            self.assertNotIn("Облачное дополнение", fh.read())
        # Back on the cloud row a probe (ready-only or a control) still skips it.
        self.baseline_path = os.path.join(self.tmp, "baseline-vkcloud.json")
        self.write_baseline()
        code, summary, _ = self.gate("--cloud-extras", "--ready-only", label="probe")
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"))
        self.assertNotIn("extra_corpora", summary)
        code, summary, _ = self.gate("--cloud-extras", "--control-burn-cpu-s", "0.01", label="ctrl")
        self.assertEqual((code, summary["verdict"]), (0, "probe-ok"))
        self.assertNotIn("extra_corpora", summary)
        import perf_nightly
        with self.assertRaises(SystemExit):
            perf_nightly.parser().parse_args(["gate-calibrate", "--data-dir", "x", "--base", "v0.4.2",
                                              "--cloud-extras"])

    def test_trace_alone_is_not_a_probe(self):
        code, summary, _ = self.gate("--cloud-extras", "--trace-resources")
        self.assertEqual(code, 0)
        self.assertIn("extra_corpora", summary)
        self.assertEqual(summary["erp_verdict"], "pass")

    def test_an_early_refusal_has_no_invented_extra_results(self):
        with open(os.path.join(self.erp, "f.txt"), "w", encoding="utf-8") as fh:
            fh.write("changed\n")
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        self.assertNotIn("extra_corpora", summary)
        self.assertNotIn("erp_verdict", summary)
        self.assertIn("source_mismatch", " ".join(summary["reasons"]))


class FullExtension(CloudCase):
    def test_one_candidate_and_one_build_then_doc3_and_crm_cold_triples(self):
        def per_doc3(values, default):
            def value(run):
                count = len(self.script.runs)
                if 10 <= count <= 12:
                    return values[count - 10]
                return default
            return value

        self.script.values["wall"] = per_doc3([10.0, 99.0, 11.0], 100.0)
        self.script.values["hwm_kb"] = per_doc3([10, 99, 11], 4 << 20)
        events = []
        warmed_paths = {"doc3": [], "crm": []}
        real_warm = gate._warm_snapshot
        real_open = gate.os.open
        real_run_pass = gate.run_pass

        def spy_warm(snap, meta, clock, times):
            cid = os.path.basename(snap)
            events.append(f"warm:{cid}")

            def spy_open(path, *args, **kwargs):
                if isinstance(path, bytes) and path.startswith(os.fsencode(snap) + b"/"):
                    warmed_paths[cid].append(os.fsdecode(os.path.relpath(path, os.fsencode(snap))))
                return real_open(path, *args, **kwargs)

            with patch.object(gate.os, "open", spy_open):
                return real_warm(snap, meta, clock, times)

        def spy_run_pass(ctx, series, ready_only, *, record, **kwargs):
            events.append(f"run:{record['corpus']['id']}:{series}{record['role'][0]}{record['k']}")
            return real_run_pass(ctx, series, ready_only, record=record, **kwargs)

        self.enterContext(patch.object(gate, "_warm_snapshot", spy_warm))
        self.enterContext(patch.object(gate, "run_pass", spy_run_pass))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (0, "pass", "pass"))
        self.assertEqual(len(self.builds), 2)
        self.assertEqual(len(summary["runs"]), 9)
        self.assertEqual([r["metric"] for r in summary["rows"]],
                         ["graph_ready_s", "graph_ready_cpu_s", "graph_resolve_s", "diagnostics_workspace_s"])
        launches = self.launches()
        self.assertEqual(len(launches), 15)
        self.assertTrue(all(item["cwd"] == self.erp for item in launches[:9]))
        self.assertTrue(all(item["cwd"] == self.data.snapshot("doc3") for item in launches[9:12]))
        self.assertTrue(all(item["cwd"] == self.data.snapshot("crm") for item in launches[12:]))
        self.assertTrue(all("--enable-tool" not in item["argv"] for item in launches[9:]))
        caches = [item["env"].get("BSL_CACHE_DIR") for item in launches]
        self.assertEqual(len(set(caches)), 15)
        self.assertTrue(all(caches))
        # ERP completes first; each small corpus warms right before its own A-c1..3.
        self.assertEqual(events[9:], [
            "warm:doc3", "run:doc3:Ac1", "run:doc3:Ac2", "run:doc3:Ac3",
            "warm:crm", "run:crm:Ac1", "run:crm:Ac2", "run:crm:Ac3",
        ])
        self.assertEqual(warmed_paths["doc3"].count("Общий модуль.bsl"), 2)
        self.assertEqual(warmed_paths["doc3"].count("bsl-analyzer.toml"), 2)
        self.assertEqual(warmed_paths["crm"].count("bsl-analyzer.toml"), 2)
        # r.json carries the corpus id and commit for each small run and keeps erp for ERP.
        erp_r = read_json(self.data.path("gates", "g1", "runs", "A-c1", "r.json"))
        self.assertEqual(erp_r["corpus"], {"id": "erp", "commit": self.erp_commit})
        for corpus_id, commit in (("doc3", self.doc3_commit), ("crm", self.crm_commit)):
            for k in (1, 2, 3):
                r_doc = read_json(self.data.path("gates", "g1", "runs", corpus_id, f"A-c{k}", "r.json"))
                self.assertEqual(r_doc["corpus"], {"id": corpus_id, "commit": commit})
        for corpus_id, local_config in (("doc3", DOC3_CONFIG), ("crm", CRM_CONFIG)):
            extra = self.extra(summary, corpus_id)
            self.assertEqual(extra["verdict"], "initial", extra["reasons"])
            self.assertEqual(extra["reasons"], [])
            meta = read_json(self.data.snapshot_meta(corpus_id))
            self.assertEqual(extra["profile"], gate.fingerprint(
                self.machine, {"commit": meta["commit"],
                               "config_sha256": meta["variants"]["builtin"]["config_sha256"]}))
            self.assertEqual(extra["protocol"], self.small_protocol(corpus_id))
            self.assertEqual(extra["config_origin"]["override"], corpus_id == "doc3")
            self.assertEqual(extra["config_origin"].get("untracked"), True if corpus_id == "doc3" else None)
            self.assertEqual(extra["config_origin"]["sha256"],
                             gate.sha256_bytes(local_config.encode()))
            self.assertIsNone(extra["baseline_sha256"])
            self.assertEqual(len(extra["warm_s"]), 2)
            self.assertGreaterEqual(extra["duration_s"], 0.0)
            self.assertEqual(extra["busy_spent_s"], 0.0)
            self.assertEqual([r["run"] for r in extra["runs"]],
                             [f"{corpus_id}/A-c{k}" for k in (1, 2, 3)])
            self.assertEqual([r["held"] for r in extra["runs"]], [True, True, True])
            self.assertTrue(all("dir" not in r for r in extra["runs"]))
            self.assertTrue(all(r["role"] == "candidate" and r["series"] == "A" for r in extra["runs"]))
            self.assertEqual([v["run"] for v in extra["run_values"]],
                             [f"{corpus_id}/A-c{k}" for k in (1, 2, 3)])
            self.assertEqual([v["candidate_sha"] for v in extra["run_values"]],
                             [summary["candidate"]["sha"]] * 3)
            self.assertEqual(set(extra["run_values"][0]["metrics"]), set(SMALL_KEYS))
            self.assertEqual([r["metric"] for r in extra["rows"]], list(SMALL_KEYS))
            for row in extra["rows"]:
                self.assertIsNone(row["R"])
                self.assertIsNone(row["delta"])
                self.assertIsNone(row["limit"])
                if row["metric"] == "graph_ready_cpu_s":
                    self.assertEqual(row["outcome"], "observation")
                else:
                    self.assertEqual(row["outcome"], "initial")
        doc3 = self.extra(summary, "doc3")
        wall = self.row_of(summary, "doc3", "graph_ready_s")
        self.assertEqual((wall["C"], wall["min"], wall["max"], wall["aggregate"]),
                         (11.0, 10.0, 99.0, "median_A"))
        hwm = self.row_of(summary, "doc3", "hwm_kb")
        self.assertEqual((hwm["C"], hwm["min"], hwm["max"], hwm["aggregate"]),
                         (99, 10, 99, "max_A"))
        crm_wall = self.row_of(summary, "crm", "graph_ready_s")
        self.assertEqual((crm_wall["C"], crm_wall["min"], crm_wall["max"]), (100.0, 100.0, 100.0))
        self.assertFalse(os.path.exists(os.path.join(self.doc3, "bsl-analyzer.toml")))
        self.assertIn("SECRET-DOC3-CONFIG", read_text(os.path.join(self.data.snapshot("doc3"),
                                                                   "bsl-analyzer.toml")))
        summary_text = read_text(self.data.path("gates", "g1", "summary.json"))
        report = read_text(self.data.path("gates", "g1", "report.md"))
        for marker in ("SECRET-DOC3-CONFIG", "SECRET-CRM-CONFIG", "SECRET-DOC3-SOURCE",
                       "SECRET-DOC3-SPACED-SOURCE"):
            self.assertNotIn(marker, summary_text)
            self.assertNotIn(marker, report)
        self.assertIn("### doc3", report)
        self.assertIn("### crm", report)
        self.assertIn("| graph_ready_s | s | median_A | 11.000 | 10.000 | 99.000 |", report)

    def test_erp_block_still_measures_both_small_corpora_and_stays_block(self):
        self.script.values["wall"] = lambda run: 150.0 if run.role == "c" else 100.0
        self.write_small_baseline("doc3")
        self.write_small_baseline("crm")
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (1, "block", "block"))
        self.assertIn("block: graph_ready_s", summary["reasons"])
        for corpus_id in ("doc3", "crm"):
            extra = self.extra(summary, corpus_id)
            self.assertEqual(len(extra["runs"]), 3)
            self.assertEqual(extra["verdict"], "warning")
            self.assertEqual(self.row_of(summary, corpus_id, "graph_ready_s")["C"], 150.0)
            self.assertEqual(self.row_of(summary, corpus_id, "graph_ready_s")["outcome"], "warning")
        self.assertEqual(summary["runs"][0]["role"] in ("base", "candidate"), True)
        self.assertEqual(len(summary["runs"]), 9)


class SmallMeasurement(CloudCase):
    def test_foreign_load_retry_is_named_and_clean_attempt_is_aggregated(self):
        self.script.values["foreign"] = lambda run: 8.0 if (len(self.script.runs) == 10 and run.attempt == 1) else 0.0
        self.script.values["wall"] = lambda run: 999.0 if (len(self.script.runs) == 10 and run.attempt == 1) else 100.0
        self.script.values["hwm_kb"] = lambda run: (99 << 20) if (len(self.script.runs) == 10 and run.attempt == 1) else (4 << 20)
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual(doc3["verdict"], "initial", doc3["reasons"])
        self.assertEqual([r["run"] for r in doc3["runs"]],
                         ["doc3/A-c1", "doc3/A-c1.2", "doc3/A-c2", "doc3/A-c3"])
        self.assertEqual([r["held"] for r in doc3["runs"]], [False, True, True, True])
        self.assertEqual(doc3["runs"][0]["reason"], "foreign_load")
        self.assertEqual([v["run"] for v in doc3["run_values"]],
                         ["doc3/A-c1.2", "doc3/A-c2", "doc3/A-c3"])
        self.assertTrue(all(v["held"] for v in doc3["run_values"]))
        self.assertGreater(doc3["busy_spent_s"], 0.0)
        self.assertEqual(summary["busy_spent_s"], 0.0)
        wall = self.row_of(summary, "doc3", "graph_ready_s")
        self.assertEqual((wall["C"], wall["min"], wall["max"]), (100.0, 100.0, 100.0))
        hwm = self.row_of(summary, "doc3", "hwm_kb")
        self.assertEqual((hwm["C"], hwm["min"], hwm["max"]), (4 << 20, 4 << 20, 4 << 20))
        report = read_text(self.data.path("gates", "g1", "report.md"))
        self.assertIn("doc3/A-c1.2", report)
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_budget_is_shared_with_erp_and_a_failed_doc3_does_not_stop_crm(self):
        self.script.values["foreign"] = lambda run: 8.0 if len(self.script.runs) == 10 else 0.0
        code, summary, _ = self.gate("--cloud-extras", "--busy-budget-min", "0")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["machine_busy"]))
        self.assertEqual([r["run"] for r in doc3["runs"]], ["doc3/A-c1"])
        self.assertEqual(doc3["runs"][0]["reason"], "foreign_load")
        self.assertEqual(doc3["run_values"], [])
        self.assertIsNone(self.row_of(summary, "doc3", "graph_ready_s")["C"])
        self.assertGreater(doc3["busy_spent_s"], 0.0)
        crm = self.extra(summary, "crm")
        self.assertEqual((crm["verdict"], len(crm["runs"])), ("initial", 3))
        self.assertIn("doc3: machine_busy", summary["reasons"])
        self.assertIn("crm", summary["extra_corpora"])

    def test_a_positive_budget_carries_spent_from_erp_and_a_failed_doc3(self):
        def wall(run):
            count = len(self.script.runs)
            if count == 2:
                return 20.0
            if count == 11:
                return 45.0
            return 100.0

        def foreign(run):
            count = len(self.script.runs)
            if count == 2 and run.attempt == 1:
                return 8.0
            if count == 11:
                return 8.0
            return 0.0

        self.script.values["wall"] = wall
        self.script.values["foreign"] = foreign
        code, summary, _ = self.gate("--cloud-extras", "--busy-budget-min", "1")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        self.assertGreaterEqual(summary["busy_spent_s"], 20.0)
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["machine_busy"]))
        self.assertEqual([r["run"] for r in doc3["runs"]], ["doc3/A-c1"])
        self.assertEqual(doc3["runs"][0]["reason"], "foreign_load")
        self.assertGreater(doc3["busy_spent_s"], 40.0)
        crm = self.extra(summary, "crm")
        self.assertEqual((crm["verdict"], len(crm["runs"])), ("initial", 3))

    def test_a_failed_run_record_is_not_counted_as_a_series(self):
        previous = gate.scenarios.McpRun.tool

        def tool(mcp_run, name, arguments, timeout=None):
            if "/runs/doc3/" in mcp_run.ctx.run_dir and name == "graph" and arguments.get("action") == "resolve" \
                    and "/A-c1" in mcp_run.ctx.run_dir:
                return 0.0, {}, "forced failure"
            return previous(mcp_run, name, arguments, timeout)

        self.enterContext(patch.object(gate.scenarios.McpRun, "tool", tool))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["call_failed"]))
        self.assertEqual([r["run"] for r in doc3["runs"]], ["doc3/A-c1", "doc3/A-c2", "doc3/A-c3"])
        self.assertEqual([r["held"] for r in doc3["runs"]], [False, True, True])
        self.assertIsNone(self.row_of(summary, "doc3", "graph_ready_s")["C"])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")
        self.assertEqual(len(self.extra(summary, "crm")["runs"]), 3)

    def test_a_snapshot_change_between_attempts_is_refused_before_the_next_run(self):
        original = corpus.verify_snapshot
        calls = {"doc3": 0}

        def verify(snap, meta, variant, config_sha256=None):
            original(snap, meta, variant, config_sha256)
            if snap == self.data.snapshot("doc3"):
                calls["doc3"] += 1
                if calls["doc3"] == 2:
                    with open(os.path.join(snap, "bsl-analyzer.toml"), "a", encoding="utf-8") as fh:
                        fh.write("\n# drift\n")

        self.enterContext(patch.object(corpus, "verify_snapshot", verify))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["snapshot_mismatch"]))
        self.assertEqual([r["run"] for r in doc3["runs"]], ["doc3/A-c1"])
        self.assertEqual([v["run"] for v in doc3["run_values"]], ["doc3/A-c1"])
        self.assertIsNone(self.row_of(summary, "doc3", "graph_ready_s")["C"])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_zero_hwm_is_missing_not_a_peak(self):
        self.script.values["hwm_kb"] = lambda run: 0 if len(self.script.runs) == 10 else 4 << 20
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]),
                         ("incomplete", ["missing_decisive:hwm_kb"]))
        hwm = self.row_of(summary, "doc3", "hwm_kb")
        self.assertIsNone(hwm["C"])
        self.assertIsNone(hwm["min"])
        self.assertIsNone(hwm["max"])
        self.assertIsNone(doc3["run_values"][0]["metrics"]["hwm_kb"])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_extra_untracked_source_after_record_is_incomplete(self):
        self.write_small_baseline("doc3")
        snap = self.data.snapshot("doc3")
        extra_dir = os.path.join(snap, "src", "cf")
        os.makedirs(extra_dir, exist_ok=True)
        with open(os.path.join(extra_dir, "Extra.bsl"), "w", encoding="utf-8") as fh:
            fh.write("Процедура Новая()\nКонецПроцедуры\n")
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["snapshot_mismatch"]))
        self.assertEqual(doc3["runs"], [])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")
        self.assertIn("doc3: snapshot_mismatch", summary["reasons"])

    def test_remaining_budget_does_not_round_above_the_next_poll(self):
        self.machine.quiet_of = lambda n: 12 <= n <= 20 or n >= 23
        code, summary, _ = self.gate("--cloud-extras", "--busy-budget-min", "1")
        self.assertEqual(code, 2)
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((summary["busy_spent_s"], doc3["busy_spent_s"], doc3["reasons"]),
                         (55.0, 5.0, ["machine_busy"]))

    def test_a_missing_decisive_aggregate_is_incomplete_but_known_values_stay(self):
        def hwm(run):
            return None if 10 <= len(self.script.runs) <= 12 else 4 << 20

        self.script.values["hwm_kb"] = hwm
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]),
                         ("incomplete", ["missing_decisive:hwm_kb"]))
        self.assertIsNone(self.row_of(summary, "doc3", "hwm_kb")["C"])
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["outcome"], "incomplete")
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_cpu_s")["outcome"], "observation")
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")


class PreparationFailures(CloudCase):
    def test_invalid_doc3_manifest_entry_leaves_crm_measured(self):
        self.write_three_manifest(doc3_config=False)
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["manifest_invalid"]))
        self.assertEqual(doc3["runs"], [])
        self.assertEqual(doc3["run_values"], [])
        self.assertEqual(set(row["outcome"] for row in doc3["rows"] if row["metric"] != "graph_ready_cpu_s"),
                         {"incomplete"})
        crm = self.extra(summary, "crm")
        self.assertEqual((crm["verdict"], len(crm["runs"])), ("initial", 3))
        self.assertIn("doc3: manifest_invalid", summary["reasons"])

    def test_warm_failure_on_second_pass_keeps_the_first_duration(self):
        real = gate.subprocess.run
        calls = []

        def run(cmd, *args, **kwargs):
            if list(cmd[:3]) == ["git", "ls-files", "-z"] and kwargs.get("cwd") == self.data.snapshot("doc3"):
                calls.append(1)
                if len(calls) == 2:
                    return gate.subprocess.CompletedProcess(cmd, 1, b"", b"")
            return real(cmd, *args, **kwargs)

        self.enterContext(patch.object(gate.subprocess, "run", run))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["warm_failed"]))
        self.assertEqual(len(doc3["warm_s"]), 1)
        self.assertGreaterEqual(doc3["warm_s"][0], 0.0)
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_manifest_changed_after_erp_check_keeps_the_block(self):
        self.script.values["wall"] = lambda run: 150.0 if run.role == "c" else 100.0

        def builder(ref, label):
            with open(self.data.path("corpora.toml"), "w", encoding="utf-8") as fh:
                fh.write('corpus = [1]\n[platform_help]\nsource = "external"\npath = "/h"\n')
            return self.builder(ref, label)

        code, summary, _ = self.gate("--cloud-extras", builder=builder)
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (1, "block", "block"))
        for corpus_id in ("doc3", "crm"):
            extra = self.extra(summary, corpus_id)
            self.assertEqual((extra["verdict"], extra["reasons"]), ("incomplete", ["manifest_invalid"]))
            self.assertEqual(len(extra["rows"]), 5)
        self.assertTrue(os.path.isfile(self.data.path("gates", "g1", "summary.json")))
        self.assertTrue(os.path.isfile(self.data.path("gates", "g1", "report.md")))

    def test_fifo_override_in_the_small_phase_does_not_block_crm(self):
        os.unlink(self.doc3_config)
        os.mkfifo(self.doc3_config)
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["config_invalid"]))
        self.assertEqual(doc3["runs"], [])
        crm = self.extra(summary, "crm")
        self.assertEqual((crm["verdict"], len(crm["runs"])), ("initial", 3))

    def test_fifo_baseline_keeps_measured_c_and_measures_crm(self):
        os.mkfifo(self.baseline_file("doc3"))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["baseline_missing"]))
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        self.assertEqual(len(doc3["runs"]), 3)
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_tracked_fifo_symlink_during_warm_is_warm_failed(self):
        repo = self.make_repo(os.path.join(self.tmp, "doc3-fifo"), "doc3-fifo")
        fifo = os.path.join(self.tmp, "tracked.fifo")
        os.mkfifo(fifo)
        os.symlink(fifo, os.path.join(repo, "link.fifo"))
        run_git("add", "-A", cwd=repo)
        run_git("commit", "-q", "-m", "link", cwd=repo)
        self.write_three_manifest(doc3_repo=repo, doc3_commit=self.rev(repo))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["warm_failed"]))
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_warm_failure_on_doc3_keeps_crm_measured(self):
        repo = self.make_repo(os.path.join(self.tmp, "doc3-warm"), "doc3-warm")
        os.symlink(os.path.join(self.tmp, "no-such-target"), os.path.join(repo, "broken.link"))
        run_git("add", "-A", cwd=repo)
        run_git("commit", "-q", "-m", "link", cwd=repo)
        self.write_three_manifest(doc3_repo=repo, doc3_commit=self.rev(repo))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["warm_failed"]))
        self.assertEqual(doc3["runs"], [])
        self.assertEqual(doc3["warm_s"], [])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")
        self.assertIn("doc3: warm_failed", summary["reasons"])

    def test_erp_incomplete_and_doc3_measure_exception_keeps_crm(self):
        previous_tool = gate.scenarios.McpRun.tool
        previous_run_pass = gate.run_pass

        def tool(mcp_run, name, arguments, timeout=None):
            if "/runs/A-b1" in mcp_run.ctx.run_dir and name == "graph" and arguments.get("action") == "resolve":
                return 0.0, {}, "forced erp base failure"
            return previous_tool(mcp_run, name, arguments, timeout)

        def run_pass(ctx, series, ready_only, *, record, **kwargs):
            if record["corpus"]["id"] == "doc3" and record["k"] == 3:
                raise RuntimeError("SECRET-MEASURE-EXCEPTION")
            return previous_run_pass(ctx, series, ready_only, record=record, **kwargs)

        self.enterContext(patch.object(gate.scenarios.McpRun, "tool", tool))
        self.enterContext(patch.object(gate, "run_pass", run_pass))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["measure_failed"]))
        self.assertEqual([v["run"] for v in doc3["run_values"]], ["doc3/A-c1", "doc3/A-c2"])
        self.assertIsNone(self.row_of(summary, "doc3", "graph_ready_s")["C"])
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")
        self.assertEqual(len(self.extra(summary, "crm")["runs"]), 3)
        self.assertIn("doc3: measure_failed", summary["reasons"])
        self.assertTrue(any(not r.startswith("doc3:") for r in summary["reasons"]))
        summary_text = read_text(self.data.path("gates", "g1", "summary.json"))
        report_text = read_text(self.data.path("gates", "g1", "report.md"))
        self.assertNotIn("SECRET-MEASURE-EXCEPTION", summary_text)
        self.assertNotIn("SECRET-MEASURE-EXCEPTION", report_text)

    def test_crm_with_override_is_manifest_invalid_while_doc3_succeeds(self):
        with open(self.data.path("corpora.toml"), "a", encoding="utf-8") as fh:
            fh.write(f'config = {json.dumps(self.doc3_config)}\n')
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "initial")
        crm = self.extra(summary, "crm")
        self.assertEqual((crm["verdict"], crm["reasons"]), ("incomplete", ["manifest_invalid"]))
        self.assertEqual(crm["runs"], [])
        self.assertIn("crm: manifest_invalid", summary["reasons"])


class SmallBaseline(CloudCase):
    def test_comparable_baseline_strict_limit_and_warning_without_trade(self):
        self.write_small_baseline("crm")
        self.write_small_baseline("doc3")
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        for corpus_id in ("doc3", "crm"):
            extra = self.extra(summary, corpus_id)
            self.assertEqual(extra["verdict"], "ok", extra["reasons"])
            for row in extra["rows"]:
                self.assertAlmostEqual(row["delta"], 0.0)
                if row["metric"] == "graph_ready_cpu_s":
                    self.assertEqual(row["outcome"], "observation")
                    self.assertIsNone(row["limit"])
                else:
                    self.assertEqual(row["outcome"], "ok")
                    self.assertAlmostEqual(row["limit"], row["R"] * 1.05)
        # R = 40, C = 42 is exactly the limit; 42.01 is warning, not block, and the
        # release still passes. The wall falling does not trade away the resolve.
        self.reset_world("g1")
        self.write_small_baseline("doc3", {"graph_ready_s": 40.0})
        self.script.values["wall"] = lambda run: 42.0 if run.role == "c" else 100.0
        code, summary, _ = self.gate("--cloud-extras", label="edge")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["outcome"], "ok")
        self.reset_world("edge")
        self.script.values["wall"] = lambda run: 42.01 if run.role == "c" else 100.0
        code, summary, _ = self.gate("--cloud-extras", label="warning")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        roww = self.row_of(summary, "doc3", "graph_ready_s")
        self.assertEqual(roww["outcome"], "warning")
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "warning")
        self.assertFalse(any("doc3" in reason for reason in summary["reasons"]))
        self.reset_world("warning")
        self.write_small_baseline("doc3", {"graph_ready_s": 200.0, "graph_resolve_s": 17.8})
        self.script.values["wall"] = lambda run: 100.0

        def elapsed(run, name):
            if name == "graph_resolve":
                return 21.36 if 10 <= len(self.script.runs) <= 12 else 17.8
            return None

        self.script.values["elapsed"] = elapsed
        code, summary, _ = self.gate("--cloud-extras", label="trade")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        trade = self.row_of(summary, "doc3", "graph_resolve_s")
        self.assertEqual(trade["outcome"], "warning")
        self.assertAlmostEqual(trade["limit"], 17.8 * 1.05)
        self.assertNotIn("basis", trade)
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "warning")

    def test_cpu_growth_is_only_observation(self):
        self.write_small_baseline("doc3")
        self.script.values["cpu"] = lambda run: 80.0 if 10 <= len(self.script.runs) <= 12 else 40.0
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        cpu = self.row_of(summary, "doc3", "graph_ready_cpu_s")
        self.assertEqual((cpu["outcome"], cpu["C"], cpu["R"]), ("observation", 80.0, 40.0))
        self.assertAlmostEqual(cpu["delta"], 1.0)
        self.assertIsNone(cpu["limit"])
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "ok")

    def test_missing_cpu_stays_observation_and_hwm_uses_own_bar(self):
        # Missing CPU does not mark an initial or compared run incomplete;
        # hwm_kb is judged strictly by 1.05 * own R, not by ERP's 7168 MiB ceiling.
        real_run_pass = gate.run_pass

        def drop_doc3_cpu(ctx, series, ready_only, *, record, **kwargs):
            found = real_run_pass(ctx, series, ready_only, record=record, **kwargs)
            if record["corpus"]["id"] == "doc3":
                found["metrics"].pop("graph_ready_cpu_s", None)
            return found

        self.enterContext(patch.object(gate, "run_pass", drop_doc3_cpu))
        code, summary, _ = self.gate("--cloud-extras", label="nocpu-init")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "initial")
        cpu_init = self.row_of(summary, "doc3", "graph_ready_cpu_s")
        self.assertEqual((cpu_init["C"], cpu_init["min"], cpu_init["max"], cpu_init["outcome"]),
                         (None, None, None, "observation"))
        self.reset_world("nocpu-init")
        above_erp_ceiling = 8 << 20  # 8192 MiB > ERP's 7168 MiB ceiling
        crm_r = 4 << 20
        crm_warn = int(crm_r * 1.06)
        self.write_small_baseline("doc3", {"hwm_kb": above_erp_ceiling})
        self.write_small_baseline("crm", {"hwm_kb": crm_r})

        def hwm(run):
            count = len(self.script.runs)
            if 10 <= count <= 12:
                return above_erp_ceiling
            if 13 <= count <= 15:
                return crm_warn
            return 4 << 20

        self.script.values["hwm_kb"] = hwm
        code, summary, _ = self.gate("--cloud-extras", label="nocpu-cmp")
        self.assertEqual((code, summary["verdict"]), (0, "pass"))
        self.assertEqual(self.extra(summary, "doc3")["verdict"], "ok")
        cpu_cmp = self.row_of(summary, "doc3", "graph_ready_cpu_s")
        self.assertEqual((cpu_cmp["C"], cpu_cmp["R"], cpu_cmp["delta"], cpu_cmp["limit"], cpu_cmp["outcome"]),
                         (None, 40.0, None, None, "observation"))
        doc3_hwm = self.row_of(summary, "doc3", "hwm_kb")
        self.assertEqual((doc3_hwm["C"], doc3_hwm["outcome"]), (above_erp_ceiling, "ok"))
        self.assertEqual(self.extra(summary, "crm")["verdict"], "warning")
        crm_hwm = self.row_of(summary, "crm", "hwm_kb")
        self.assertEqual(crm_hwm["outcome"], "warning")
        self.assertAlmostEqual(crm_hwm["limit"], crm_r * 1.05)

    def test_swapped_records_and_invalid_shape_keep_c_and_bytes(self):
        doc3_doc = self.small_doc("doc3", {"graph_ready_s": 50.0})
        crm_doc = self.small_doc("crm", {"graph_ready_s": 80.0})
        write_json(self.baseline_file("doc3"), crm_doc)
        write_json(self.baseline_file("crm"), doc3_doc)
        before_doc3 = read_bytes(self.baseline_file("doc3"))
        before_crm = read_bytes(self.baseline_file("crm"))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (2, "incomplete", "pass"))
        for corpus_id in ("doc3", "crm"):
            extra = self.extra(summary, corpus_id)
            self.assertEqual(extra["verdict"], "incomplete")
            self.assertTrue(any(r.startswith("record_profile_mismatch:") for r in extra["reasons"]),
                            extra["reasons"])
            self.assertIn("record_protocol_mismatch:corpus", extra["reasons"])
            row = self.row_of(summary, corpus_id, "graph_ready_s")
            self.assertEqual((row["C"], row["R"], row["delta"], row["outcome"]),
                             (100.0, None, None, "incomplete"))
        self.assertEqual(read_bytes(self.baseline_file("doc3")), before_doc3)
        self.assertEqual(read_bytes(self.baseline_file("crm")), before_crm)

    def test_missing_file_is_initial_while_a_dangling_link_is_incomplete(self):
        self.write_small_baseline("crm")
        missing = os.path.join(self.cloud_dir, "gone.json")
        os.symlink(missing, self.baseline_file("doc3"))
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]), ("incomplete", ["baseline_missing"]))
        self.assertIsNone(doc3["baseline_sha256"])
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["outcome"], "incomplete")
        self.assertEqual(self.extra(summary, "crm")["verdict"], "ok")
        self.assertTrue(os.path.islink(self.baseline_file("doc3")))

    def test_corrupt_baseline_is_incomplete_without_losing_values_or_sibling(self):
        with open(self.baseline_file("doc3"), "w", encoding="utf-8") as fh:
            fh.write('{"bad": "SECRET-BASELINE-MARKER')
        before = read_bytes(self.baseline_file("doc3"))
        self.write_small_baseline("crm")
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual(doc3["verdict"], "incomplete")
        self.assertEqual(doc3["reasons"], ["baseline_invalid:not_json"])
        self.assertEqual(len(doc3["runs"]), 3)
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        self.assertIsNone(self.row_of(summary, "doc3", "graph_ready_s")["R"])
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["outcome"], "incomplete")
        self.assertEqual(self.extra(summary, "crm")["verdict"], "ok")
        self.assertIn("doc3: baseline_invalid:not_json", summary["reasons"])
        self.assertEqual(read_bytes(self.baseline_file("doc3")), before)
        self.assertNotIn("SECRET-BASELINE-MARKER", json.dumps(summary))
        report = read_text(self.data.path("gates", "g1", "report.md"))
        self.assertNotIn("SECRET-BASELINE-MARKER", report)

    def test_unprintable_keys_in_a_small_record_keep_the_erp_decision(self):
        self.write_small_baseline("crm")
        doc = self.small_doc("doc3")
        doc["metrics"]["\ud800"] = {}
        with open(self.baseline_file("doc3"), "w", encoding="utf-8") as fh:
            json.dump(doc, fh, ensure_ascii=True)
        self.script.values["wall"] = lambda run: 150.0 if run.role == "c" else 100.0
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"], summary["erp_verdict"]), (1, "block", "block"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual(doc3["verdict"], "incomplete")
        self.assertTrue(any(reason.startswith("baseline_invalid") for reason in doc3["reasons"]))
        raw = read_bytes(self.data.path("gates", "g1", "summary.json"))
        self.assertIn(b"erp_verdict", raw)
        raw.decode("utf-8")
        self.assertEqual(self.extra(summary, "crm")["verdict"], "warning")

    def test_a_huge_integer_baseline_value_is_invalid_keeping_measured_rows(self):
        doc = self.small_doc("doc3")
        doc["metrics"]["graph_ready_s"]["value"] = 10 ** 400
        write_json(self.baseline_file("doc3"), doc)
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]),
                         ("incomplete", ["baseline_invalid:graph_ready_s"]))
        self.assertEqual(len(doc3["rows"]), 5)
        row = self.row_of(summary, "doc3", "graph_ready_s")
        self.assertEqual((row["C"], row["min"], row["max"], row["R"], row["delta"]),
                         (100.0, 100.0, 100.0, None, None))
        self.assertEqual(len(doc3["runs"]), 3)
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")
        # A recursion-limited JSON document is also a reason, never an exception.
        path = self.baseline_file("doc3")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("[" * 100000 + "]" * 100000)
        self.assertEqual(gate.Baseline(path).reasons, ["baseline_invalid:not_json"])

    def test_tiny_baseline_value_never_emits_infinity(self):
        self.write_small_baseline("doc3", {"graph_ready_s": 1e-310})
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]),
                         ("incomplete", ["baseline_invalid:graph_ready_s"]))
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        raw = read_bytes(self.data.path("gates", "g1", "summary.json"))
        self.assertNotIn(b"Infinity", raw)
        json.loads(raw.decode("utf-8"), parse_constant=lambda token: (_ for _ in ()).throw(ValueError(token)))
        self.assertEqual(self.extra(summary, "crm")["verdict"], "initial")

    def test_bool_or_null_profile_and_protocol_fields_are_mismatches(self):
        doc = self.small_doc("doc3")
        doc["profile"]["gate_schema"] = True
        write_json(self.baseline_file("doc3"), doc)
        code, summary, _ = self.gate("--cloud-extras")
        self.assertEqual((code, summary["verdict"]), (2, "incomplete"))
        doc3 = self.extra(summary, "doc3")
        self.assertEqual((doc3["verdict"], doc3["reasons"]),
                         ("incomplete", ["record_profile_mismatch:gate_schema"]))
        self.assertEqual(self.row_of(summary, "doc3", "graph_ready_s")["C"], 100.0)
        profile = self.small_profile("doc3")
        protocol = self.small_protocol("doc3")
        baseline = gate.Baseline(self.baseline_file("doc3"))
        self.assertIn("record_profile_mismatch:gate_schema",
                      gate._extra_baseline_reasons(baseline, profile, protocol))
        clean = self.small_doc("doc3")
        clean["profile"] = profile
        clean["protocol"] = {**protocol, "extra_null": None}
        write_json(self.baseline_file("doc3"), clean)
        self.assertIn("record_protocol_mismatch:extra_null",
                      gate._extra_baseline_reasons(gate.Baseline(self.baseline_file("doc3")),
                                                   profile, protocol))

    def test_record_contract_reasons_profile_protocol_keys_and_noise(self):
        path = self.baseline_file("doc3")
        doc = self.write_small_baseline("doc3")
        baseline = gate.Baseline(path)
        self.assertFalse(baseline.cloud)
        self.assertEqual(baseline.reasons, [])
        profile = self.small_profile("doc3")
        protocol = self.small_protocol("doc3")
        self.assertEqual(baseline.incomparable(profile, protocol), [])
        self.assertEqual(baseline.incomparable(profile),
                         ["record_protocol_mismatch:corpus,mode,role,series,variant"])
        self.assertEqual(gate._extra_baseline_reasons(baseline, profile, protocol), [])
        # Only kernel and rustc are ignored in the profile.
        changed = {**doc["profile"], "kernel": "other", "rustc": "rustc other"}
        doc["profile"] = changed
        write_json(path, doc)
        self.assertEqual(gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol), [])
        for field in ("source_commit", "config_sha256", "cpu_model", "mem_total"):
            mutated = {**doc, "profile": {**changed, field: "other-" + field}}
            write_json(path, mutated)
            reasons = gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol)
            self.assertIn(f"record_profile_mismatch:{field}", reasons)
        # Protocol is compared with the measured one, not the file's own.
        for field, bad_value in (("corpus", "erp"), ("series", "B"), ("role", "base"),
                                 ("mode", "diff"), ("variant", "help")):
            mutated = {**doc, "protocol": {**protocol, field: bad_value}}
            write_json(path, mutated)
            self.assertIn(f"record_protocol_mismatch:{field}",
                          gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol))
        # Shape: exact five keys, no tolerance, valid entries.
        mutated = {**doc, "metrics": {**doc["metrics"], "references_1_s": doc["metrics"]["graph_ready_s"]}}
        write_json(path, mutated)
        self.assertIn("baseline_invalid:references_1_s",
                      gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol))
        missing = {key: value for key, value in doc["metrics"].items() if key != "hwm_kb"}
        write_json(path, {**doc, "metrics": missing})
        self.assertIn("baseline_invalid:hwm_kb",
                      gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol))
        for bad_entry in (
            {**doc["metrics"]["graph_ready_s"], "noise": {"value": 0.01}},
            {**doc["metrics"]["graph_ready_s"], "noise": {"value": 0.0}},
            {**doc["metrics"]["graph_ready_s"], "value": -1},
            {**doc["metrics"]["graph_ready_s"], "unit": "ms"},
            {**doc["metrics"]["graph_ready_s"], "aggregate": "max_A"},
            {**doc["metrics"]["graph_ready_s"],
             "evidence": {k: v for k, v in doc["metrics"]["graph_ready_s"]["evidence"].items() if k != "runs"}},
        ):
            mutated = {**doc, "metrics": {**doc["metrics"], "graph_ready_s": bad_entry}}
            write_json(path, mutated)
            self.assertIn("baseline_invalid:graph_ready_s",
                          gate._extra_baseline_reasons(gate.Baseline(path), profile, protocol))
        os.unlink(path)
        absent = gate.Baseline(path)
        self.assertTrue(absent.absent)
        self.assertEqual(absent.reasons, ["baseline_missing"])
        os.mkdir(path)
        unreadable_dir = gate.Baseline(path)
        self.assertFalse(unreadable_dir.absent)
        self.assertEqual(unreadable_dir.reasons, ["baseline_missing"])
        os.rmdir(path)
        os.symlink(os.path.join(self.cloud_dir, "nowhere"), path)
        dangling = gate.Baseline(path)
        self.assertFalse(dangling.absent)
        self.assertEqual(dangling.reasons, ["baseline_missing"])
        self.assertEqual(gate._extra_baseline_reasons(dangling, profile, protocol), ["baseline_missing"])
