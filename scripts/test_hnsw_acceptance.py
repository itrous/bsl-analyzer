"""Чистая арифметика приёмочной матрицы HNSW: процентили, recall с ties, фазы publish.

Запуск: `cd scripts && python3 test_hnsw_acceptance.py`.
"""

import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "central-postgres-search"))

import hnsw_acceptance as harness  # noqa: E402


class PercentileTests(unittest.TestCase):
    def test_nearest_rank_without_interpolation(self):
        values = [10, 20, 30, 40, 50]
        self.assertEqual(harness.nearest_rank(values, 50), 30)
        self.assertEqual(harness.nearest_rank(values, 95), 50)
        self.assertEqual(harness.nearest_rank([7], 50), 7)
        self.assertIsNone(harness.nearest_rank([], 50))

    def test_unsorted_input_is_ordered_first(self):
        self.assertEqual(harness.nearest_rank([50, 10, 30, 20, 40], 50), 30)

    def test_percentile_out_of_range_is_refused(self):
        with self.assertRaises(ValueError):
            harness.nearest_rank([1], 0)


class PublishPhaseTests(unittest.TestCase):
    STDERR = """
[5/5] Populating serving semantic index (CurrentSnapshotOnly; 3 changed files; 0 deletions; 2 phases; parent: -)...
      [1/2] Prepare semantic rows — batch 1
      [1/2] Prepare semantic rows done in 350ms (120 rows)
      [2/2] Write serving rows done in 1.2s (120 rows)
      Done in 2.0s — total 120 rows (copied 0, inserted 120, missing embeddings 0)
"""

    def test_phases_and_total_are_parsed_from_printed_lines(self):
        parsed = harness.parse_publish_phases(self.STDERR)
        self.assertEqual(
            parsed["phases"],
            {"Prepare semantic rows": 350.0, "Write serving rows": 1200.0},
        )
        self.assertEqual(parsed["total_ms"], 2000.0)
        self.assertEqual(parsed["total_rows"], 120)
        self.assertEqual(harness.serving_phase_ms(parsed), 1550.0)

    def test_an_interrupted_publish_has_no_total(self):
        parsed = harness.parse_publish_phases("      [1/2] Prepare semantic rows done in 10ms (1 rows)")
        self.assertEqual(parsed["phases"], {"Prepare semantic rows": 10.0})
        self.assertIsNone(parsed["total_ms"])
        self.assertIsNone(parsed["total_rows"])


class RecallTests(unittest.TestCase):
    def test_perfect_recall(self):
        exact = [((str(index),), float(index)) for index in range(10)]
        self.assertEqual(harness.recall_at_k(exact, exact, 10), 1.0)

    def test_missing_half(self):
        exact = [(str(index), float(index)) for index in range(10)]
        ann = exact[:5] + [(f"x{index}", 100.0 + index) for index in range(5)]
        self.assertEqual(harness.recall_at_k(exact, ann, 10), 0.5)

    def test_ties_on_the_top_k_boundary_count(self):
        exact = [(f"k{index}", float(index)) for index in range(10)]
        # Одиннадцатый ключ equidistant с десятым: эквивалентный результат не штрафуется.
        tied = ("tied", 9.0)
        ann = exact[:9] + [tied] + [("miss", 50.0)]
        self.assertEqual(harness.recall_at_k(exact, ann, 10), 1.0)

    def test_empty_ground_truth_is_not_a_recall(self):
        self.assertIsNone(harness.recall_at_k([], [("a", 1.0)], 10))


class VerdictTests(unittest.TestCase):
    def test_recall_thresholds_are_judged_per_slice(self):
        self.assertEqual(harness.recall_verdict({"100": [0.99, 0.95]}), [])
        problems = harness.recall_verdict({"100": [0.80, 0.95]})
        self.assertTrue(problems and "mean recall" in problems[0])

    def test_large_slices_must_be_half_the_exact_time_and_use_hnsw(self):
        metrics = {
            "100": {
                "exact_p50_ms": 100.0,
                "exact_p95_ms": 200.0,
                "ann_p50_ms": 40.0,
                "ann_p95_ms": 90.0,
                "ann_plan_uses_hnsw": True,
            }
        }
        self.assertEqual(harness.timing_verdict(metrics), [])
        metrics["100"]["ann_plan_uses_hnsw"] = False
        self.assertTrue(any("HNSW" in problem for problem in harness.timing_verdict(metrics)))

    def test_narrow_slice_keeps_the_looser_threshold(self):
        metrics = {
            "1": {
                "exact_p50_ms": 100.0,
                "exact_p95_ms": 100.0,
                "ann_p50_ms": 110.0,
                "ann_p95_ms": 115.0,
                "ann_plan_uses_hnsw": False,
            }
        }
        self.assertEqual(harness.timing_verdict(metrics), [])

    def test_publish_without_index_over_threshold_is_a_problem(self):
        batches = [
            {"label": "a", "catalog": "none", "catalog_matches": True, "serving_ms": 2500.0},
            {"label": "b", "catalog": "index", "catalog_matches": True, "serving_ms": 100.0},
        ]
        self.assertTrue(any("p95" in problem for problem in harness.publish_verdict(batches)))

    def test_publish_threshold_is_compared_in_milliseconds(self):
        # 250 ms is far below the 2 s threshold; a millisecond value compared with 2.0 would
        # pass here too, so the control is just below the real limit.
        fine = [{"label": "a", "catalog": "none", "catalog_matches": True, "serving_ms": 250.0}]
        self.assertEqual(harness.publish_verdict(fine), [])
        edge = [{"label": "a", "catalog": "none", "catalog_matches": True, "serving_ms": 2001.0}]
        self.assertTrue(any("p95" in problem for problem in harness.publish_verdict(edge)))

    def test_batch_in_the_wrong_catalog_state_is_invalid(self):
        batches = [
            {"label": "a", "catalog": "none", "catalog_matches": False, "serving_ms": 100.0},
        ]
        problems = harness.publish_verdict(batches)
        self.assertTrue(any("catalog" in problem for problem in problems))


class QuerySetTests(unittest.TestCase):
    def test_perturbation_keeps_the_dimension_and_shifts_the_vector(self):
        shifted = harness.perturb_vector("[1,0,0.5,-1]")
        self.assertEqual(len(shifted.strip("[]").split(",")), 4)
        self.assertNotEqual(shifted, "[1,0,0.5,-1]")

    def test_generated_vectors_have_the_requested_dimension_and_are_deterministic(self):
        first = harness.generated_embeddings(8, 3, "seed")
        second = harness.generated_embeddings(8, 3, "seed")
        self.assertEqual(first, second)
        self.assertEqual(len(first), 3)
        self.assertTrue(all(len(vector.strip("[]").split(",")) == 8 for vector in first))

    def test_managed_index_name_matches_the_stored_identifier(self):
        self.assertEqual(
            harness.managed_index_name("bsl_search"), "idx_bsl_search_serving_semantic_hnsw"
        )
        long_name = harness.managed_index_name("a" * 38)
        self.assertEqual(len(long_name), harness.IDENTIFIER_LIMIT)
        self.assertTrue(long_name.startswith("idx_" + "a" * 38 + "_serving_semantic"))

    def test_every_loaded_slice_is_measured(self):
        facts = {"model": "model", "dimension": 1024}
        specs = harness.slice_specs(facts, 64)
        self.assertEqual(
            set(specs),
            {"100", "10", "1", "0.1", "other-model", "other-dim", "collection"},
        )
        self.assertEqual(specs["other-model"]["model"], "hnsw-alt-model")
        self.assertEqual(specs["other-dim"]["dimension"], 64)
        self.assertEqual(specs["collection"]["collection"], "code")


class ReportCompletenessTests(unittest.TestCase):
    def test_missing_sections_never_produce_a_positive_verdict(self):
        missing = harness.report_completeness({"facts": {}}, None, None, None)
        self.assertTrue(any("build.json" in item for item in missing))
        self.assertTrue(any("queries.json" in item for item in missing))
        self.assertTrue(any("publish.json" in item for item in missing))

    def test_empty_slices_and_provisional_recall_are_incomplete(self):
        load = {"facts": {}}
        build = {}
        queries = {"slices": {"100": {"skipped": "empty slice"}}, "recall_is_final": False}
        publish = {"batches": []}
        missing = harness.report_completeness(load, build, queries, publish)
        self.assertTrue(any("measured slice" in item for item in missing))
        self.assertTrue(any("measured publish batch" in item for item in missing))
        self.assertTrue(any("provisional" in item for item in missing))

    def test_an_empty_payload_is_not_a_measurement(self):
        missing = harness.report_completeness({"facts": {}}, {}, None, None)
        self.assertTrue(any("facts.rows" in item for item in missing))
        self.assertTrue(any("corpus_sha256" in item for item in missing))
        self.assertTrue(any("no valid managed index" in item for item in missing))
        self.assertTrue(any("before/after" in item for item in missing))

    def test_a_full_final_matrix_needs_nothing(self):
        load = {
            "facts": {
                "rows": 1000,
                "indexed_rows": 1000,
                "model": "model",
                "dimension": 1024,
                "schema_version": 4,
            },
            "corpus_sha256": "abc",
            "server_at_copy": {"postgres": "18.7", "pgvector": "0.8.7"},
        }
        build = {
            "index_state": "index",
            "before": {"rows": 1000},
            "after": {"rows": 1000},
            "index_bytes": 1024,
        }
        queries = {
            "slices": {"100": {"rows": 1000}},
            "recall_is_final": True,
        }
        publish = {"batches": [{"label": "a"}]}
        self.assertEqual(harness.report_completeness(load, build, queries, publish), [])


class SafetyTests(unittest.TestCase):
    def test_live_schemas_are_refused(self):
        for schema in ("bsl_reference", "bsl_niagara_ut"):
            with self.assertRaises(SystemExit):
                harness.refuse_live_target(schema)
        harness.refuse_live_target("hnsw_acceptance_copy")

    def test_dsn_secrets_do_not_reach_the_report(self):
        redacted = harness.redact_dsn("postgres://user:secret@ai-01:5433/bsl_search")
        self.assertNotIn("secret", redacted)
        self.assertEqual(redacted, "ai-01:5433/bsl_search")

    def test_slice_masks_are_deterministic_shares_of_a_thousand(self):
        self.assertEqual(
            [harness.slice_mask(name) for name in ("100", "10", "1", "0.1")],
            [1000, 100, 10, 1],
        )

    def test_bind_replaces_placeholders_with_quoted_literals(self):
        sql = "SELECT :vector::text::vector WHERE snapshot_id = :snapshot AND dimension = :dimension"
        bound = harness.bind(sql, {"vector": "[1,0,0,0]", "snapshot": "a'b", "dimension": 4})
        self.assertIn("'[1,0,0,0]'::text::vector", bound)
        self.assertIn("snapshot_id = 'a''b'", bound)
        self.assertIn("dimension = '4'", bound)


if __name__ == "__main__":
    unittest.main()
