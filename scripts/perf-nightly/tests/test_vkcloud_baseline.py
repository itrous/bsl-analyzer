"""Contract of the checked-in cloud record and its measurement profile."""

import json
import os
import tempfile
import unittest

import gate
import verdict


PATH = os.path.join(os.path.dirname(gate.__file__), "baseline-vkcloud.json")


class CloudBaseline(unittest.TestCase):
    def test_checked_in_record_is_comparable_and_judged(self):
        baseline = gate.Baseline(PATH)
        self.assertEqual(baseline.reasons, [])
        self.assertEqual(baseline.incomparable(baseline.profile), [])
        self.assertEqual(set(baseline.metrics), set(verdict.GATE_RECORD))
        for key in verdict.GATE_RECORD:
            self.assertIsNone(baseline.problem(key), key)

        metrics = {key: entry["value"] for key, entry in baseline.metrics.items()}
        record = {"held": True, "runs": 3, "metrics": metrics}
        round_ = gate.new_round()
        for side in ("base", "candidate", "B"):
            round_[side] = [record] * 3
        section = gate.record_section(baseline, baseline.profile, [round_], verdict.GATE_RECORD, False)
        self.assertEqual(section["verdict"], "pass", section["reasons"])
        self.assertEqual(gate.memory_base_row(baseline, baseline.profile, [round_])["outcome"], "ok")
        larger = {**record, "metrics": {**metrics, "hwm_kb": metrics["hwm_kb"] * 1.06}}
        round_["candidate"] = [larger] * 3
        self.assertEqual(gate.record_row("hwm_kb", baseline, [], [round_])["outcome"], "block")
        self.assertEqual(gate.memory_base_row(baseline, baseline.profile, [round_])["outcome"], "block")

    def test_malformed_memory_noise_is_not_treated_as_absent(self):
        with open(PATH, encoding="utf-8") as source:
            doc = json.load(source)
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "baseline-vkcloud.json")
            for noise in ({"base_A_noise": {"value": "wide"}}, {"value": "wide"}):
                with self.subTest(noise=noise):
                    doc["metrics"]["hwm_kb"]["noise"] = noise
                    with open(path, "w", encoding="utf-8") as target:
                        json.dump(doc, target)
                    baseline = gate.Baseline(path)
                    memory = gate.memory_base_row(baseline, baseline.profile, [])
                    self.assertEqual((memory["outcome"], memory["reason"]),
                                     ("incomplete", "record_no_noise:hwm_A_kb"))

    def test_missing_and_corrupt_record_are_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "baseline-vkcloud.json")
            self.assertIn("baseline_missing", gate.Baseline(path).reasons)
            with open(PATH, encoding="utf-8") as source:
                doc = json.load(source)
            doc["metrics"]["graph_ready_s"]["value"] = -1
            with open(path, "w", encoding="utf-8") as target:
                json.dump(doc, target)
            self.assertEqual(gate.Baseline(path).invalid("graph_ready_s"), "baseline_invalid:graph_ready_s")
