"""Protocol and comparison checks for the local acceptance scenarios."""

import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import bench_acceptance as bench
from bench_lsp import workspace_manifest
from lsp_client import LspClient, LspError, RequestTimeout

FAKE_SERVER = os.path.join(os.path.dirname(__file__), "fake_server.py")


class InputCase(unittest.TestCase):
    def test_corpus_manifest_includes_all_inputs_except_git_in_design_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("z", "target/a", ".bsl-analyzer/b", ".git/ignored"):
                path = Path(tmp, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(name.encode())
            manifest = workspace_manifest(tmp, corpus=True)
            self.assertEqual([x["path"] for x in manifest["files"]],
                             ["z", ".bsl-analyzer/b", "target/a"])
            digest = hashlib.sha256()
            for entry in manifest["files"]:
                digest.update(entry["path"].encode() + b"\0")
                digest.update(bytes.fromhex(entry["sha256"]))
            self.assertEqual(manifest["sha256"], digest.hexdigest())

    def test_utf16_position_and_symbol_validation(self):
        self.assertEqual(bench.position_in_text("😀 Валюты\n", 1, 3, "Валюты"),
                         {"line": 0, "character": 3})
        with self.assertRaises(ValueError):
            bench.position_in_text("Другой", 1, 1, "Валюты")
        with self.assertRaises(ValueError):
            bench.position_in_text("Валюты", 0, 1, "Валюты")


class ProtocolCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.client = None

    def tearDown(self):
        if self.client:
            self.client.close()
        self.tmp.cleanup()

    def spawn(self, scenario):
        self.client = LspClient([sys.executable, FAKE_SERVER, scenario,
                                 os.path.join(self.tmp.name, "wire.jsonl")],
                                default_timeout=1)
        self.client.initialize("file:///workspace")
        return self.client

    def test_loading_matches_begin_token_and_ignores_foreign_end(self):
        client = self.spawn("acceptance")
        loading = bench.wait_loading(client, 1)
        self.assertEqual(loading["token"], "loading-token")
        self.assertLess(loading["begin_at"], loading["end_at"])
        self.assertTrue(client.request("textDocument/documentSymbol", {}).ok)

    def test_foreign_end_alone_never_proves_loading(self):
        client = self.spawn("acceptance_no_loading")
        with self.assertRaises(RequestTimeout):
            bench.wait_loading(client, .05)

    def test_first_diagnostics_rejects_wrong_uri_and_version_but_accepts_empty(self):
        client = self.spawn("acceptance")
        result = bench.open_document(client, "file:///correct.bsl", "Текст", 1, 1)
        self.assertEqual(result["params"]["uri"], "file:///correct.bsl")
        self.assertEqual(result["params"]["version"], 1)
        self.assertEqual(result["params"]["diagnostics"], [])
        self.assertGreaterEqual(result["received_at"], result["opened_at"])

    def test_unversioned_diagnostics_requires_the_only_open(self):
        client = self.spawn("acceptance_unversioned")
        result = bench.open_document(client, "file:///correct.bsl", "Текст", 1, 1)
        self.assertNotIn("version", result["params"])
        self.assertEqual(result["version_proof"], "single-didOpen-after-loading")

    def test_wrong_uri_times_out_and_exit_is_not_a_valid_result(self):
        client = self.spawn("acceptance_wrong_uri")
        with self.assertRaises(RequestTimeout):
            bench.open_document(client, "file:///correct.bsl", "Текст", 1, .05)
        client.close()
        client = self.spawn("acceptance_exit")
        with self.assertRaises(LspError):
            bench.open_document(client, "file:///correct.bsl", "Текст", 1, 1)

    def test_empty_references_are_saved_and_fail_the_control(self):
        client = self.spawn("acceptance")
        result = bench.references_request(client, "file:///correct.bsl",
                                          {"line": 0, "character": 0}, True, 1)
        self.assertEqual(result["locations"], [])
        self.assertFalse(bench.has_control(result["locations"], "file:///correct.bsl",
                                           {"line": 0, "character": 0}))

    def test_references_timeout_and_process_exit_are_saved_as_errors(self):
        client = self.spawn("acceptance_references_timeout")
        result = bench.references_request(client, "file:///correct.bsl",
                                          {"line": 0, "character": 0}, True, .05)
        self.assertIn("timed out", result["error"])
        client.close()
        client = self.spawn("acceptance_references_exit")
        result = bench.references_request(client, "file:///correct.bsl",
                                          {"line": 0, "character": 0}, True, 1)
        self.assertIn("closed", result["error"])

    def test_control_requires_uri_and_full_containing_range(self):
        locations = [{"uri": "file:///a.bsl", "range": {
            "start": {"line": 1, "character": 3}, "end": {"line": 1, "character": 9}}}]
        self.assertTrue(bench.has_control(locations, "file:///a.bsl", {"line": 1, "character": 4}))
        self.assertFalse(bench.has_control(locations, "file:///a.bsl", {"line": 1, "character": 9}))
        self.assertFalse(bench.has_control(locations, "file:///b.bsl", {"line": 1, "character": 4}))

    def test_reference_sets_are_compared_across_corpus_copies(self):
        span = {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 5}}
        baseline = {"scenario": "references", "symbol": "Валюты", "errors": [],
                    "compatibility": {"corpus": "same"}, "references": [
                        {"temperature": "cold", "error": None,
                         "passed": True,
                         "known_locations": [{"path": "a.bsl", "range": span}]},
                        {"temperature": "warm", "error": None,
                         "passed": True,
                         "known_locations": [{"path": "a.bsl", "range": span}]}]}
        candidate = bench.json.loads(bench.json.dumps(baseline))
        candidate["references"][0]["known_locations"].append({"path": "b.bsl", "range": span})
        summary = bench.compare_references(baseline, candidate)
        self.assertTrue(summary["baseline_preserved"])
        self.assertFalse(summary["sets_equal"])
        self.assertEqual(len(summary["samples"]["cold"]["added"]), 1)
        candidate["references"][1]["known_locations"] = []
        self.assertFalse(bench.compare_references(baseline, candidate)["baseline_preserved"])

    def test_reference_comparison_keeps_preservation_separate_from_acceptance_and_errors(self):
        sample = {"error": None, "passed": True, "known_locations": []}
        baseline = {"scenario": "references", "symbol": "Валюты", "errors": [],
                    "compatibility": {}, "references": [
                        {"temperature": t, **sample} for t in ("cold", "warm")]}
        candidate = bench.json.loads(bench.json.dumps(baseline))
        candidate["references"][0]["passed"] = False
        summary = bench.compare_references(baseline, candidate)
        self.assertTrue(summary["baseline_preserved"])
        self.assertFalse(summary["candidate_passed"])
        self.assertFalse(summary["passed"])
        root = Path(self.tmp.name)
        baseline_path, candidate_path = root / "baseline.json", root / "candidate.json"
        bench.write_json(baseline_path, baseline)
        bench.write_json(candidate_path, candidate)
        command = [sys.executable, bench.__file__, "--reference-baseline", str(baseline_path),
                   "--reference-candidate", str(candidate_path)]
        result = subprocess.run([*command, "--out", str(root / "failed-control")], capture_output=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertTrue(bench.json.loads((root / "failed-control/comparison.json").read_text())
                        ["baseline_preserved"])
        baseline["references"][0]["error"] = "request timed out"
        baseline["references"].pop()
        summary = bench.compare_references(baseline, candidate)
        self.assertFalse(summary["passed"])
        self.assertIsNone(summary["baseline_preserved"])
        self.assertEqual(len(summary["errors"]), 2)
        self.assertIn("timed out", summary["errors"][0])
        bench.write_json(baseline_path, baseline)
        result = subprocess.run([*command, "--out", str(root / "failed-protocol")], capture_output=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertTrue((root / "failed-protocol/comparison.json").is_file())

    def test_startup_records_endpoint_before_semantic_request_and_distinct_pids(self):
        workspace = Path(self.tmp.name, "corpus")
        workspace.mkdir()
        (workspace / "module.bsl").write_bytes("\ufeffСправочники.Валюты;\r\n".encode("utf-8"))
        runs = []
        for index in range(2):
            out = Path(self.tmp.name, f"out{index}")
            out.mkdir()
            args = bench.argparse.Namespace(
                workspace=str(workspace), did_open_file="module.bsl", expected_document_sha256=None,
                owned_xdg_root=str(Path(self.tmp.name, f"cache{index}")), run_label="cold",
                out=str(out), binary=sys.executable, timeout=1, boot_timeout=1,
                initialization_options={}, scenario="startup", dependent_line=1,
                dependent_column=13, dependent_symbol="Валюты",
            )
            run = {"compatibility": {}, "errors": []}
            def spawn(_command, **kwargs):
                self.assertEqual(_command, [str(Path(sys.executable).resolve()),
                                             "lsp", "--mode", "stdio"])
                return LspClient([sys.executable, FAKE_SERVER, "acceptance",
                                  str(out / "wire.jsonl")], **kwargs)
            with mock.patch.object(bench, "LspClient", side_effect=spawn):
                bench.run_session(args, run)
            runs.append(run)
            self.assertEqual(run["errors"], [])
            self.assertEqual(run["exit_code"], 0)
            self.assertGreater(run["metrics"]["diagnostics_vmhwm_kb"], 0)
            self.assertLess(run["diagnostics"]["memory"]["sampled_at"],
                            run["dependent_request"]["memory_before"]["sampled_at"])
            transcript = bench.json.loads((out / "transcript.json").read_text())
            requests = [item["method"] for item in transcript
                        if item["dir"] == "out" and item["id"] is not None]
            self.assertEqual(requests, ["initialize", "textDocument/hover", "shutdown"])
            wire = [bench.json.loads(line) for line in (out / "wire.jsonl").read_text().splitlines()]
            opened = next(m for m in wire if m.get("method") == "textDocument/didOpen")
            self.assertEqual(opened["params"]["textDocument"]["text"], "Справочники.Валюты;\r\n")
        self.assertNotEqual(runs[0]["pid"], runs[1]["pid"])


class ComparisonCase(unittest.TestCase):
    def rows(self, values):
        return [{"errors": [], "scenario": "startup", "compatibility": {"corpus": "same"},
                 "metrics": {"loading_s": v, "first_diagnostics_s": v,
                             "diagnostics_vmhwm_kb": v * 100}}
                for v in values]

    def test_noise_tolerance_is_frozen_from_baseline_per_metric(self):
        summary = bench.compare_startup(self.rows([99, 100, 101]),
                                        self.rows([101, 100, 101]))
        self.assertTrue(summary["baseline_stable"])
        self.assertTrue(summary["passed"])
        self.assertEqual(summary["metrics"]["loading_s"]["tolerance"], 1)
        self.assertEqual(summary["metrics"]["diagnostics_vmhwm_kb"]["tolerance"], 100)

    def test_unstable_or_incompatible_series_cannot_pass(self):
        self.assertFalse(bench.compare_startup(self.rows([94, 100, 106]),
                                              self.rows([90, 90, 90]))["passed"])
        candidates = self.rows([100, 100, 100])
        candidates[0]["compatibility"]["corpus"] = "different"
        with self.assertRaises(ValueError):
            bench.compare_startup(self.rows([100, 100, 100]), candidates)
        with self.assertRaises(ValueError):
            bench.compare_startup(self.rows([100, 100]), self.rows([100, 100, 100]))

    def test_paired_series_keeps_frozen_tolerance_and_reports_stable_median_shift(self):
        calibration = bench.compare_startup(self.rows([99, 100, 101]), [])
        result = bench.compare_startup(self.rows([100, 101, 102]), self.rows([102, 102, 102]),
                                       frozen_metrics=calibration["metrics"])
        self.assertTrue(result["passed"])
        self.assertEqual(result["metrics"]["loading_s"]["tolerance"], 1)
        self.assertEqual(result["metrics"]["loading_s"]["ceiling"], 102)
        shifted = bench.compare_startup(self.rows([103, 103, 103]),
                                        self.rows([103, 103, 103]),
                                        frozen_metrics=calibration["metrics"])
        self.assertTrue(shifted["passed"])
        self.assertTrue(shifted["baseline_stable"])
        self.assertFalse(shifted["metrics"]["loading_s"]["drift_ok"])
        self.assertEqual(shifted["metrics"]["loading_s"]["ceiling"], 104)
        pairs = self.rows([100, 100, 100])
        candidates = self.rows([100, 100, 100])
        for index, (base, candidate) in enumerate(zip(pairs, candidates)):
            base["started_at_unix"] = index * 2
            candidate["started_at_unix"] = index * 2 + 1
        bench.validate_alternation(pairs, candidates)
        candidates[0]["started_at_unix"] = 20
        with self.assertRaises(ValueError):
            bench.validate_alternation(pairs, candidates)

    def test_cli_requires_tolerance_frozen_before_candidate_and_unchanged_baseline(self):
        with tempfile.TemporaryDirectory() as tmp:
            baseline, candidates, paired = [], [], []
            for label, rows, paths in (("baseline", self.rows([99, 100, 101]), baseline),
                                       ("candidate", self.rows([100, 100, 100]), candidates),
                                       ("paired", self.rows([100, 100, 100]), paired)):
                for index, row in enumerate(rows):
                    row["started_at_unix"] = 0
                    path = Path(tmp, f"{label}{index}.json")
                    bench.write_json(path, row)
                    paths.append(str(path))
            script = str(Path(bench.__file__))
            freeze = Path(tmp, "freeze")
            result = subprocess.run([sys.executable, script, "--baseline", *baseline,
                                     "--out", str(freeze)], capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            common = [sys.executable, script, "--baseline", *baseline,
                      "--candidate", *candidates, "--frozen-baseline",
                      str(freeze / "comparison.json"), "--paired-baseline", *paired]
            result = subprocess.run([*common, "--out", str(Path(tmp, "early"))], capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"before baseline tolerance", result.stderr)
            started = bench.time.time()
            for paths, offset in ((paired, 0), (candidates, 1)):
                for index, path in enumerate(paths):
                    row = bench.json.loads(Path(path).read_text())
                    row["started_at_unix"] = started + index * 2 + offset
                    bench.write_json(path, row)
            unpaired = common[:common.index("--paired-baseline")]
            result = subprocess.run([*unpaired, "--out", str(Path(tmp, "unpaired"))], capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"--paired-baseline", result.stderr)
            result = subprocess.run([*common, "--out", str(Path(tmp, "valid"))], capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            row = bench.json.loads(Path(baseline[0]).read_text())
            row["metrics"]["loading_s"] = 100
            bench.write_json(baseline[0], row)
            result = subprocess.run([*common, "--out", str(Path(tmp, "changed"))], capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"differ from the frozen", result.stderr)


if __name__ == "__main__":
    unittest.main()
