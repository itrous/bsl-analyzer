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


SMALL_KEYS = ("graph_ready_s", "graph_resolve_s", "diagnostics_workspace_s",
              "graph_ready_cpu_s", "hwm_kb")
SEED_CANDIDATE = "d8399442a8780dfbd22529cb5d509b34cf5a5a15"
SEED_FINISHED_AT = "2026-12-17T00:06:48+00:00"
SEED_SUMMARY = "remote/control-3c-20261216T224352Z/summary.json"
RATCHET_KEYS = frozenset(("graph_resolve_s", "graph_ready_cpu_s"))
RATCHET_CANDIDATE = "ed121715e09e97af5b18a2f8d9b9d510c41ae9b3"
RATCHET_FINISHED_AT = "2026-12-28T23:32:11+00:00"
RATCHET_SUMMARY = "remote/row-2026-12-29-agy/summary.json"
RATCHET_VM = {"flavor": "STD3-16-32", "server_id": "d36991f3-1e32-4f0c-aeea-47f4f3d29620"}
RATCHET_BASE_SHA = "4e595548285746e10c2fe4386ada5ac434d80a34"
SEED_TRANSFER_NOTE = (
    f"Значение перенесено как цель на протокол с fast_path_calls без пересъёма "
    f"(первоисточник: initial, {SEED_SUMMARY})."
)
RATCHET_TRANSFER_NOTE = (
    f"Значение перенесено как цель на протокол с fast_path_calls без пересъёма "
    f"(первоисточник: ratchet, {RATCHET_SUMMARY})."
)
EXPECTED_PROFILES = {
    "doc3": {
        "config_sha256": "d2c662e11e01e0506de221fbf3796a4ffb08fe198edf370aafcd127dafdaf8ae",
        "cpu_model": "Intel Xeon Processor (Icelake)",
        "gate_schema": 1,
        "harness_schema": 1,
        "kernel": "6.8.0-134-generic",
        "mem_total": "31 GiB",
        "nproc": 16,
        "rustc": "rustc 1.100.1 (20ddd0171 2026-11-25)",
        "source_commit": "117b7afbf27a5afb83583b6c0637aa7552e81752",
    },
    "crm": {
        "config_sha256": "f32e2b766d212046f129ccabd43a1a182276d54c7ed5ac7bf9667e0b40480f25",
        "cpu_model": "Intel Xeon Processor (Icelake)",
        "gate_schema": 1,
        "harness_schema": 1,
        "kernel": "6.8.0-134-generic",
        "mem_total": "31 GiB",
        "nproc": 16,
        "rustc": "rustc 1.100.1 (20ddd0171 2026-11-25)",
        "source_commit": "cf4ece7e8f45df537f5e077d389183aad4a18bd3",
    },
}


def small_baseline_path(corpus_id):
    return os.path.join(os.path.dirname(gate.__file__), f"baseline-vkcloud-{corpus_id}.json")


class CloudSmallBaselines(unittest.TestCase):
    def test_small_records_pass_s3_contract_for_their_own_id(self):
        for corpus_id in ("doc3", "crm"):
            with self.subTest(corpus_id=corpus_id):
                baseline = gate.Baseline(small_baseline_path(corpus_id))
                self.assertEqual(baseline.reasons, [])
                self.assertEqual(set(baseline.metrics), set(SMALL_KEYS))
                profile = EXPECTED_PROFILES[corpus_id]
                protocol = gate._extra_protocol(corpus_id)
                self.assertTrue(gate._same_json_value(baseline.profile, profile))
                self.assertTrue(gate._same_json_value(baseline.protocol, protocol))
                self.assertEqual(baseline.incomparable(profile, protocol, strict=True), [])
                self.assertEqual(gate._extra_baseline_reasons(baseline, profile, protocol), [])
                runs = [f"{corpus_id}/A-c1", f"{corpus_id}/A-c2", f"{corpus_id}/A-c3"]
                for key in SMALL_KEYS:
                    entry = baseline.metrics[key]
                    # Small records carry no home-measured tolerance: S3 checks
                    # them with `invalid` and `noise_absent`, not `problem`.
                    self.assertIsNone(baseline.invalid(key), key)
                    self.assertNotIn("noise", entry)
                    self.assertEqual((entry["unit"], entry["aggregate"]), verdict.GATE_RECORD[key])
                    if key in RATCHET_KEYS:
                        self.assertEqual(entry["record_sha"], RATCHET_CANDIDATE)
                        self.assertEqual(entry["measured_at"], RATCHET_FINISHED_AT)
                        self.assertEqual(entry["evidence"], {
                            "kind": "owner_target", "summary": RATCHET_SUMMARY, "role": "candidate",
                            "series": "A", "runs": runs, "confirmation": None,
                            "vm": RATCHET_VM, "base_sha": RATCHET_BASE_SHA,
                            "note": RATCHET_TRANSFER_NOTE,
                        })
                    else:
                        self.assertEqual(entry["record_sha"], SEED_CANDIDATE)
                        self.assertEqual(entry["measured_at"], SEED_FINISHED_AT)
                        self.assertEqual(entry["evidence"], {
                            "kind": "owner_target", "summary": SEED_SUMMARY, "role": "candidate",
                            "series": "A", "runs": runs, "confirmation": None,
                            "note": SEED_TRANSFER_NOTE,
                        })

    def test_swapping_doc3_and_crm_records_is_rejected(self):
        for own, other in (("doc3", "crm"), ("crm", "doc3")):
            with self.subTest(own=own, other=other):
                baseline = gate.Baseline(small_baseline_path(own))
                self.assertEqual(baseline.reasons, [])
                reasons = gate._extra_baseline_reasons(
                    baseline, EXPECTED_PROFILES[other], gate._extra_protocol(other))
                self.assertTrue(any(reason.startswith("record_profile_mismatch:") for reason in reasons),
                                reasons)
                self.assertTrue(any(reason.startswith("record_protocol_mismatch:") for reason in reasons),
                                reasons)
