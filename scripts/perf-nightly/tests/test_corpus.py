"""Working config, snapshot verification (И7) and call points (И8)."""

import json
import os
import shutil
import subprocess
import tempfile
import tomllib
import unittest

from helpers import MODULE, Workspace, run_git

import common
import corpus
from common import HarnessError

HELP = {"source": "external", "path": "/data/help/pkg"}


class EditConfig(unittest.TestCase):
    original = ('# comment kept\r\n[source]\r\nroot = "src"\r\n\r\n[analysis]\r\ndiff_base = "vendor"\r\n'
                'other = 1\r\n\r\n[platform_help]\r\nsource = "auto"\r\n\r\n[features]\r\nx = "y"\r\n')

    def test_full_drops_diff_base_and_replaces_help_keeping_the_rest_verbatim(self):
        text = corpus.edit_config(self.original, HELP, "full", None)
        corpus.check_variant(self.original, text, HELP, "full", None)
        self.assertNotIn("diff_base", text)
        self.assertNotIn('source = "auto"', text)
        self.assertTrue(text.startswith('# comment kept\r\n[source]\r\nroot = "src"\r\n'))
        self.assertIn('[features]\r\nx = "y"\r\n', text)
        self.assertNotIn("\n", text.replace("\r\n", ""), "line endings stay CRLF")
        self.assertEqual(tomllib.loads(text)["platform_help"], HELP)

    def test_diff_sets_the_ref_in_an_existing_or_a_new_analysis_section(self):
        text = corpus.edit_config(self.original.replace('"vendor"', '"main"'), HELP, "diff", "vendor")
        self.assertEqual(tomllib.loads(text)["analysis"], {"diff_base": "vendor", "other": 1})
        bare = '[source]\nroot = "src"\n'
        text = corpus.edit_config(bare, HELP, "diff", "vendor")
        self.assertEqual(tomllib.loads(text)["analysis"], {"diff_base": "vendor"})
        self.assertTrue(text.startswith(bare))

    def test_builtin_variant_has_no_help_section(self):
        text = corpus.edit_config(self.original, None, "full", None)
        self.assertNotIn("platform_help", tomllib.loads(text))

    def test_a_nested_array_line_is_not_a_section_header(self):
        text = '[analysis]\nexclude = [\n  ["src"],\n  ["x"]\n]\ndiff_base = "vendor"\n'
        out = corpus.edit_config(text, None, "full", None)
        corpus.check_variant(text, out, None, "full", None)
        self.assertNotIn("diff_base", out)

    def test_comments_after_the_help_section_are_kept(self):
        text = '[platform_help]\nsource = "none"\n# Анализ\n[analysis]\nx = 1\n'
        out = corpus.edit_config(text, HELP, "full", None)
        self.assertIn("# Анализ\n[analysis]\n", out)
        self.assertNotIn('"none"', out)

    def test_the_search_baseline_is_dropped_with_its_subtables(self):
        text = ('[search]\nmode = "x"\n\n[search.baseline]\nbackend = "postgres"\n\n'
                '[search.baseline.postgres.credential_helper]\nargs = [\n  "vault",\n]\n\n'
                '[[search.baseline.workspace_code.policy.branches]]\nmatch = "vendor"\n\n'
                '# kept\n[features]\nx = 1\n')
        out = corpus.edit_config(text, HELP, "full", None)
        corpus.check_variant(text, out, HELP, "full", None)
        parsed = tomllib.loads(out)
        self.assertEqual(parsed["search"], {"mode": "x"})
        self.assertEqual(parsed["features"], {"x": 1})
        self.assertIn("# kept\n[features]", out)

    def test_quoted_and_spaced_table_names_are_recognised(self):
        text = ('[search."baseline"]\nbackend = "postgres"\n\n[ search . \'baseline\' . postgres ]\nhost = "h"\n\n'
                '["analysis"]\ndiff_base = "vendor"\nx = 1\n')
        out = corpus.edit_config(text, HELP, "full", None)
        corpus.check_variant(text, out, HELP, "full", None)
        self.assertNotIn("search", tomllib.loads(out))
        self.assertEqual(tomllib.loads(out)["analysis"], {"x": 1})

    def test_a_quoted_part_with_a_dot_is_one_key(self):
        text = '[search."baseline.x"]\nmode = "y"\n\n[search.baseline]\nbackend = "postgres"\n'
        out = corpus.edit_config(text, HELP, "full", None)
        corpus.check_variant(text, out, HELP, "full", None)
        self.assertEqual(tomllib.loads(out)["search"], {"baseline.x": {"mode": "y"}})

    def test_check_variant_refuses_a_surviving_search_baseline(self):
        text = '[search.baseline]\nbackend = "postgres"\n'
        with self.assertRaisesRegex(HarnessError, "search.baseline"):
            corpus.check_variant(text, text + '\n[platform_help]\nsource = "external"\npath = "/data/help/pkg"\n',
                                 HELP, "full", None)

    def test_check_variant_refuses_an_edit_that_touched_other_keys(self):
        text = corpus.edit_config(self.original, HELP, "full", None).replace('x = "y"', 'x = "z"')
        with self.assertRaises(HarnessError):
            corpus.check_variant(self.original, text, HELP, "full", None)


class Manifest(unittest.TestCase):
    def test_a_duplicate_corpus_id_is_refused(self):
        import tempfile
        entry = '[[corpus]]\nid = "ut"\nlabel = "x"\nsource_repo = "/r"\ncommit = "{c}"\nmode = "full"\n'
        with tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False) as fh:
            fh.write('[platform_help]\nsource = "external"\npath = "/h"\n'
                     + entry.format(c="a" * 40) + entry.format(c="b" * 40))
        self.addCleanup(os.remove, fh.name)
        with self.assertRaisesRegex(HarnessError, "twice"):
            corpus.load_manifest(fh.name)


class Positions(unittest.TestCase):
    def test_utf16_column_counts_the_bom_on_the_first_line_only(self):
        data = "﻿А Тест\r\nБв Тест".encode()
        first = data.index("Тест".encode())
        second = data.rindex("Тест".encode())
        self.assertEqual(corpus.lsp_position(data, first), (0, 3))
        self.assertEqual(corpus.lsp_position(data, second), (1, 3))

    def test_identifier_start_check(self):
        data = MODULE.encode()
        start = data.index("Тест".encode())
        self.assertTrue(corpus.check_ident_start(data, start))
        self.assertFalse(corpus.check_ident_start(data, start + len("Т".encode())))
        self.assertFalse(corpus.check_ident_start(data, start + 1), "inside a UTF-8 sequence")

    def test_select_points_takes_the_lowest_id_of_a_feature_and_class(self):
        doc = {"points": [{"id": "document_symbol/common_small/02", "relative_path": "b"},
                          {"id": "document_symbol/common_large/01", "relative_path": "a"},
                          {"id": "document_symbol/form_large/03", "relative_path": "c"}]}
        chosen = corpus.select_points(doc)
        self.assertEqual(chosen["F_small"]["relative_path"], "b")
        self.assertEqual([p["relative_path"] for p in chosen["F_rot"]], ["a", "b", "c"])
        self.assertNotIn("Q", chosen)


class SnapshotVerify(Workspace):
    def diff_snapshot(self):
        vendor = subprocess.run(["git", "rev-parse", "vendor"], cwd=self.source, check=True,
                                capture_output=True, text=True).stdout.strip()
        manifest = {"platform_help": self.manifest["platform_help"], "corpora": {"ut": {
            **self.manifest["corpora"]["crm"], "id": "ut", "mode": "diff",
            "diff_base_ref": "vendor", "diff_base_sha": vendor}}}
        meta = corpus.make_snapshot(self.data, manifest, "ut")
        snap = self.data.snapshot("ut")
        corpus.prepare_snapshot(snap, meta, "help")
        return snap, meta

    def test_a_private_config_replaces_the_committed_one(self):
        # The committed config of a corpus can be one the measured versions refuse
        # (an unknown key); the snapshot then starts from a private copy instead.
        override = os.path.join(self.tmp, "override.toml")
        with open(override, "w", encoding="utf-8") as fh:
            fh.write('[source]\nroot = "."\n\n[analysis]\ndiff_base = "vendor"\n')
        crm = {**self.manifest["corpora"]["crm"], "config": override}
        shutil.rmtree(self.snap)
        meta = corpus.make_snapshot(self.data, {**self.manifest, "corpora": {"crm": crm}}, "crm")
        text = meta["variants"]["help"]["text"]
        self.assertIn('root = "."', text)
        self.assertNotIn("checked_environments", text)
        self.assertNotIn("diff_base", text, "full mode still drops it")
        self.assertTrue(meta["config_origin"]["override"])
        corpus.prepare_snapshot(self.snap, meta, "help")
        corpus.verify_snapshot(self.snap, meta, "help")

    def test_moved_diff_base_ref_is_refused(self):
        snap, meta = self.diff_snapshot()
        run_git("branch", "-f", "vendor", "HEAD", cwd=snap)
        run_git("commit", "-q", "--allow-empty", "-m", "x", cwd=snap)
        run_git("branch", "-f", "vendor", "HEAD", cwd=snap)
        run_git("checkout", "-q", "--detach", meta["commit"], cwd=snap)
        with self.assertRaisesRegex(HarnessError, "diff_base"):
            corpus.verify_snapshot(snap, meta, "help")

    def test_an_extra_tracked_change_is_refused(self):
        with open(os.path.join(self.snap, "Модули", "Малый.bsl"), "a", encoding="utf-8") as fh:
            fh.write("// x\n")
        with self.assertRaisesRegex(HarnessError, "changed besides the config"):
            corpus.verify_snapshot(self.snap, self.meta, "help")

    def test_the_config_of_another_variant_is_refused(self):
        corpus.prepare_snapshot(self.snap, self.meta, "builtin")
        with self.assertRaisesRegex(HarnessError, "`help` variant"):
            corpus.verify_snapshot(self.snap, self.meta, "help")

    def test_head_off_the_manifest_commit_is_refused(self):
        run_git("commit", "-q", "--allow-empty", "-m", "x", cwd=self.snap)
        with self.assertRaisesRegex(HarnessError, "HEAD"):
            corpus.verify_snapshot(self.snap, self.meta, "help")


class PointsVerify(Workspace):
    def test_a_changed_byte_in_a_point_file_is_refused(self):
        chosen = corpus.select_points(corpus.load_points(self.data, "crm")[0])
        corpus.verify_points(self.snap, chosen)
        path = os.path.join(self.snap, chosen["F"]["relative_path"])
        with open(path, "r+b") as fh:
            fh.seek(len(MODULE.encode()) - 2)
            fh.write(b"X")
        with self.assertRaisesRegex(HarnessError, "file hash differs"):
            corpus.verify_points(self.snap, chosen)

    def test_an_offset_inside_a_word_is_refused(self):
        chosen = corpus.select_points(corpus.load_points(self.data, "crm")[0])
        chosen["P_hover"] = {**chosen["P_hover"], "offset": chosen["P_hover"]["offset"] + 2}
        with self.assertRaisesRegex(HarnessError, "identifier start"):
            corpus.verify_points(self.snap, chosen)



class SnapshotSources(unittest.TestCase):
    """A config that is absent from the commit is read only from an explicit
    private source; tracked configs keep the previous selection and refusals."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="perf-corpus-test-")
        self.addCleanup(self._tmp.cleanup)
        self.tmp = self._tmp.name
        self.data = common.Data(os.path.join(self.tmp, "data"))
        self.help_path = os.path.join(self.tmp, "help.json")
        with open(self.help_path, "w", encoding="utf-8") as fh:
            fh.write("{}")

    def repo(self, name: str, config: str | None = None, mode: str = "full") -> tuple[str, str, str | None]:
        path = os.path.join(self.tmp, name)
        os.makedirs(os.path.join(path, "src"))
        run_git("init", "-q", "-b", "main", cwd=path)
        run_git("config", "user.email", "t@t", cwd=path)
        run_git("config", "user.name", "t", cwd=path)
        with open(os.path.join(path, "src", "Модуль.bsl"), "w", encoding="utf-8") as fh:
            fh.write(MODULE)
        if config is not None:
            with open(os.path.join(path, "bsl-analyzer.toml"), "w", encoding="utf-8") as fh:
                fh.write(config)
        run_git("add", "-A", cwd=path)
        run_git("commit", "-q", "-m", name, cwd=path)
        sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=path, check=True,
                             capture_output=True, text=True).stdout.strip()
        run_git("branch", "vendor", "HEAD", cwd=path)
        return path, sha, config

    def manifest(self, entries: list[dict]) -> dict:
        lines = [f'[platform_help]\nsource = "external"\npath = "{self.help_path}"\n']
        for entry in entries:
            lines.append("[[corpus]]")
            for key, value in entry.items():
                lines.append(f"{key} = {json.dumps(value)}")
            lines.append("")
        path = os.path.join(self.tmp, "corpora.toml")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("\n".join(lines))
        return corpus.load_manifest(path)

    def override(self, name: str, text: str) -> str:
        path = os.path.join(self.tmp, f"{name}.toml")
        with open(path, "w", encoding="utf-8", newline="") as fh:
            fh.write(text)
        return path

    def test_doc3_without_blob_uses_only_the_explicit_override_and_ignores_leftover(self):
        repo, sha, _ = self.repo("doc3")
        original = '# private\n[source]\nroot = "src/cf"\n\n[analysis]\ndiff_base = "vendor"\n'
        cfg = self.override("doc3", original)
        manifest = self.manifest([{"id": "doc3", "label": "Документооборот", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        # An existing snapshot holds a stale file on disk; without an override it
        # is still refused, and with one it is never read.
        snap = self.data.snapshot("doc3")
        os.makedirs(os.path.dirname(snap), exist_ok=True)
        run_git("clone", "--no-checkout", repo, snap, cwd=self.tmp)
        run_git("checkout", "--detach", sha, cwd=snap)
        with open(os.path.join(snap, "bsl-analyzer.toml"), "w", encoding="utf-8") as fh:
            fh.write('[source]\nroot = "stale"\n')
        broken = self.manifest([{"id": "doc3", "label": "Документооборот", "source_repo": repo,
                                 "commit": sha, "mode": "full"}])
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, broken, "doc3")
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        self.assertEqual(meta["config_origin"], {
            "override": True, "untracked": True,
            "sha256": common.sha256_bytes(original.encode())})
        for name in ("help", "builtin"):
            self.assertIn(name, meta["variants"])
            self.assertNotIn("stale", meta["variants"][name]["text"])
            self.assertEqual(meta["variants"][name]["config_sha256"],
                             common.sha256_bytes(meta["variants"][name]["text"].encode()))
        builtin = meta["variants"]["builtin"]["text"]
        self.assertIn('root = "src/cf"', builtin)
        self.assertNotIn("diff_base", builtin)
        self.assertNotIn("platform_help", tomllib.loads(builtin))
        self.assertIn("platform_help", tomllib.loads(meta["variants"]["help"]["text"]))
        # The source repository is never touched.
        self.assertFalse(os.path.exists(os.path.join(repo, "bsl-analyzer.toml")))
        corpus.prepare_snapshot(snap, meta, "builtin")
        with open(os.path.join(snap, "bsl-analyzer.toml"), "rb") as fh:
            self.assertEqual(fh.read(), builtin.encode())
        corpus.verify_snapshot(snap, meta, "builtin")
        # Repeating an equal variant does not rewrite its bytes.
        old = 1_600_000_000_000_000_000
        os.utime(os.path.join(snap, "bsl-analyzer.toml"), ns=(old, old))
        corpus.prepare_snapshot(snap, meta, "builtin")
        self.assertEqual(os.stat(os.path.join(snap, "bsl-analyzer.toml")).st_mtime_ns, old)

    def test_doc3_shadow_creates_an_untracked_config_first_and_on_repeat(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "Документооборот", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        shadow = os.path.join(self.tmp, "shadow")
        corpus.prepare_snapshot(snap, meta, "builtin")
        corpus.prepare_shadow(snap, shadow, meta, "builtin")
        path = os.path.join(shadow, "bsl-analyzer.toml")
        self.assertTrue(os.path.isfile(path))
        self.assertFalse(os.path.islink(path))
        with open(path, "rb") as fh:
            text = fh.read()
        self.assertIn(b'workspace_diagnostics = "all"', text)
        self.assertFalse(os.path.exists(os.path.join(repo, "bsl-analyzer.toml")))
        # The shadow has its own SHA from the variant it holds, not the snapshot's.
        with self.assertRaisesRegex(HarnessError, "`builtin` variant"):
            corpus.verify_snapshot(shadow, meta, "builtin")
        old = 1_600_000_000_000_000_000
        os.utime(path, ns=(old, old))
        corpus.prepare_shadow(snap, shadow, meta, "builtin")
        with open(path, "rb") as fh:
            self.assertEqual(fh.read(), text)
        self.assertEqual(os.stat(path).st_mtime_ns, old)
        self.assertFalse(os.path.islink(path))

    def test_a_bad_putative_source_is_refused_without_fallback(self):
        repo, sha, _ = self.repo("doc3")
        missing = os.path.join(self.tmp, "no-such.toml")
        for name, cfg in (("missing", missing),
                          ("binary", os.path.join(self.tmp, "binary.toml")),
                          ("broken", os.path.join(self.tmp, "broken.toml"))):
            with self.subTest(name=name):
                if name == "binary":
                    with open(cfg, "wb") as fh:
                        fh.write(b"\xff\xfe\x00")
                elif name == "broken":
                    with open(cfg, "w", encoding="utf-8") as fh:
                        fh.write("[source\nroot = ")
                manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                           "commit": sha, "mode": "full", "config": cfg}])
                with self.assertRaises(HarnessError):
                    corpus.make_snapshot(self.data, manifest, "doc3")
        # No file appeared in the snapshot or the source repository.
        snap = self.data.snapshot("doc3")
        if os.path.isdir(snap):
            self.assertFalse(os.path.exists(os.path.join(snap, "bsl-analyzer.toml")))
        self.assertFalse(os.path.exists(os.path.join(repo, "bsl-analyzer.toml")))

    def test_untracked_config_never_follows_a_symlink(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        target = os.path.join(self.tmp, "target.toml")
        with open(target, "w", encoding="utf-8") as fh:
            fh.write("keep me\n")
        os.symlink(target, os.path.join(snap, "bsl-analyzer.toml"))
        with self.assertRaises(HarnessError):
            corpus.prepare_snapshot(snap, meta, "builtin")
        with open(target, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), "keep me\n")
        self.assertTrue(os.path.islink(os.path.join(snap, "bsl-analyzer.toml")))

    def test_tracked_diff_corpora_keep_their_committed_config_without_override(self):
        config = ('[source]\nroot = "src"\n\n[analysis]\ndiff_base = "vendor"\n\n'
                  '[features]\nchecked_environments = ["Сервер"]\n')
        for name in ("erp", "ut"):
            with self.subTest(corpus=name):
                repo, sha, _ = self.repo(name, config)
                manifest = self.manifest([{"id": name, "label": name, "source_repo": repo,
                                           "commit": sha, "mode": "diff", "diff_base_ref": "vendor",
                                           "diff_base_sha": sha}])
                meta = corpus.make_snapshot(self.data, manifest, name)
                self.assertEqual(meta["config_origin"], {
                    "override": False, "sha256": common.sha256_bytes(config.encode())})
                self.assertNotIn("untracked", meta["config_origin"])
                self.assertIn('diff_base = "vendor"', meta["variants"]["help"]["text"])
                self.assertIn('checked_environments = ["Сервер"]', meta["variants"]["help"]["text"])
                self.assertNotIn('source = "auto"', meta["variants"]["help"]["text"])
                corpus.prepare_snapshot(self.data.snapshot(name), meta, "help")
                corpus.verify_snapshot(self.data.snapshot(name), meta, "help")

    def test_lombard_uses_its_distinct_override_over_the_tracked_file(self):
        committed = '[source]\nroot = "committed"\n\n[features]\nchecked_environments = ["Сервер"]\n'
        override_text = '[source]\nroot = "private"\n'
        repo, sha, _ = self.repo("lombard", committed)
        cfg = self.override("lombard", override_text)
        manifest = self.manifest([{"id": "lombard", "label": "Lombard", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "lombard")
        self.assertEqual(meta["config_origin"], {
            "override": True, "sha256": common.sha256_bytes(override_text.encode())})
        self.assertNotIn("untracked", meta["config_origin"])
        self.assertIn('root = "private"', meta["variants"]["builtin"]["text"])
        self.assertNotIn("committed", meta["variants"]["builtin"]["text"])
        with open(os.path.join(repo, "bsl-analyzer.toml"), encoding="utf-8") as fh:
            self.assertEqual(fh.read(), committed)
        corpus.prepare_snapshot(self.data.snapshot("lombard"), meta, "builtin")
        corpus.verify_snapshot(self.data.snapshot("lombard"), meta, "builtin")

    def test_crm_full_tracked_config_has_no_untracked_flag(self):
        config = ('[source]\nroot = "src/cf"\n\n[analysis]\ndiff_base = "vendor"\n')
        repo, sha, _ = self.repo("crm", config)
        manifest = self.manifest([{"id": "crm", "label": "ЦРМ", "source_repo": repo,
                                   "commit": sha, "mode": "full"}])
        meta = corpus.make_snapshot(self.data, manifest, "crm")
        self.assertFalse(meta["config_origin"]["override"])
        self.assertNotIn("untracked", meta["config_origin"])
        self.assertNotIn("diff_base", meta["variants"]["help"]["text"])
        corpus.prepare_snapshot(self.data.snapshot("crm"), meta, "help")
        corpus.verify_snapshot(self.data.snapshot("crm"), meta, "help")

    def test_deleted_tracked_config_with_override_is_still_refused(self):
        config = '[source]\nroot = "src"\n\n[features]\nx = 1\n'
        repo, sha, _ = self.repo("lombard", config)
        cfg = self.override("lombard", '[source]\nroot = "private"\n')
        manifest = self.manifest([{"id": "lombard", "label": "Lombard", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        corpus.make_snapshot(self.data, manifest, "lombard")
        snap = self.data.snapshot("lombard")
        os.remove(os.path.join(snap, "bsl-analyzer.toml"))
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "lombard")

    def test_a_symlinked_snapshot_root_pointing_at_the_source_is_refused(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        snap = self.data.snapshot("doc3")
        os.makedirs(os.path.dirname(snap), exist_ok=True)
        os.symlink(repo, snap)
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "doc3")
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus._open_root_nofollow(snap)
        # The same target through a symlink in an intermediate component.
        os.unlink(snap)
        os.rmdir(os.path.dirname(snap))
        os.symlink(self.tmp, os.path.dirname(snap))
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "doc3")
        self.assertFalse(os.path.exists(os.path.join(repo, "bsl-analyzer.toml")))

    def test_shadow_preparation_refuses_a_snapshot_root_replaced_by_a_link(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        os.rename(snap, snap + ".old")
        os.symlink(repo, snap)
        shadow = os.path.join(self.tmp, "shadow-new")
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.prepare_shadow(snap, shadow, meta, "builtin")
        self.assertFalse(os.path.exists(os.path.join(repo, ".git", "worktrees", "shadow-new")))

    def test_a_private_override_that_is_the_snapshot_config_is_refused(self):
        repo, sha, _ = self.repo("doc3")
        snap = self.data.snapshot("doc3")
        os.makedirs(os.path.dirname(snap), exist_ok=True)
        run_git("clone", "-q", repo, snap, cwd=self.tmp)
        cfg = os.path.join(snap, "bsl-analyzer.toml")
        original = '[source]\nroot = "src"\n\n[analysis]\ndiff_base = "vendor"\n'
        with open(cfg, "w", encoding="utf-8") as fh:
            fh.write(original)
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "doc3")
        with open(cfg, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), original)

    def test_tracked_corpus_reads_a_private_override_through_a_symlink(self):
        committed = '[source]\nroot = "committed"\n'
        repo, sha, _ = self.repo("lombard", committed)
        private = self.override("lombard", '[source]\nroot = "private"\n')
        link = os.path.join(self.tmp, "current.toml")
        os.symlink(private, link)
        manifest = self.manifest([{"id": "lombard", "label": "Lombard", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": link}])
        meta = corpus.make_snapshot(self.data, manifest, "lombard")
        self.assertIn('root = "private"', meta["variants"]["builtin"]["text"])
        self.assertTrue(meta["config_origin"]["override"])
        snap = self.data.snapshot("lombard")
        corpus.prepare_snapshot(snap, meta, "builtin")
        corpus.verify_snapshot(snap, meta, "builtin")

    def test_an_extra_untracked_or_ignored_source_file_is_refused(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        corpus.prepare_snapshot(snap, meta, "builtin")
        extra = os.path.join(snap, "src", "Extra.bsl")
        with open(extra, "w", encoding="utf-8") as fh:
            fh.write("// extra\n")
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.verify_snapshot(snap, meta, "builtin")
        os.unlink(extra)
        with open(os.path.join(snap, ".git", "info", "exclude"), "a", encoding="utf-8") as fh:
            fh.write("ignored.bsl\n")
        with open(os.path.join(snap, "ignored.bsl"), "w", encoding="utf-8") as fh:
            fh.write("// ignored\n")
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.verify_snapshot(snap, meta, "builtin")
        os.unlink(os.path.join(snap, "ignored.bsl"))
        corpus.verify_snapshot(snap, meta, "builtin")

    def test_a_source_repository_used_as_snapshot_or_shadow_root_is_refused(self):
        repo, sha, _ = self.repo("data/snapshots/doc3")
        personal = os.path.join(repo, "bsl-analyzer.toml")
        with open(personal, "w", encoding="utf-8") as fh:
            fh.write("personal = true\n")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "doc3")
        with open(personal, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), "personal = true\n")
        # A normal snapshot whose shadow path is the source repository itself.
        source, source_sha, _ = self.repo("origin-doc3")
        manifest2 = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": source,
                                    "commit": source_sha, "mode": "full", "config": cfg}])
        data2 = common.Data(os.path.join(self.tmp, "data2"))
        meta = corpus.make_snapshot(data2, manifest2, "doc3")
        snap = data2.snapshot("doc3")
        corpus.prepare_snapshot(snap, meta, "builtin")
        other = os.path.join(self.tmp, "shadow-source")
        os.makedirs(other)
        with open(os.path.join(other, "bsl-analyzer.toml"), "w", encoding="utf-8") as fh:
            fh.write("keep = true\n")
        meta_shadow = {**meta, "source_repo": other}
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.prepare_shadow(snap, other, meta_shadow, "builtin")
        with open(os.path.join(other, "bsl-analyzer.toml"), encoding="utf-8") as fh:
            self.assertEqual(fh.read(), "keep = true\n")

    def test_new_snapshot_through_symlinked_snapshots_into_source_is_refused_first(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        os.makedirs(self.data.root, exist_ok=True)
        os.symlink(repo, self.data.path("snapshots"))
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "doc3")
        self.assertFalse(os.path.exists(os.path.join(repo, "doc3")))
        self.assertFalse(os.path.exists(os.path.join(repo, "doc3.json")))

    def test_tracked_snapshots_under_a_symlinked_data_dir_still_repeat(self):
        config = '[source]\nroot = "src"\n'
        repo, sha, _ = self.repo("crm-symlink", config)
        disk = os.path.join(self.tmp, "disk")
        os.makedirs(disk)
        link = os.path.join(self.tmp, "data-link")
        os.symlink(disk, link)
        data = common.Data(link)
        manifest = self.manifest([{"id": "crm", "label": "CRM", "source_repo": repo,
                                   "commit": sha, "mode": "full"}])
        meta = corpus.make_snapshot(data, manifest, "crm")
        corpus.prepare_snapshot(data.snapshot("crm"), meta, "builtin")
        again = corpus.make_snapshot(data, manifest, "crm")
        self.assertEqual(again["commit"], meta["commit"])
        corpus.prepare_snapshot(data.snapshot("crm"), again, "builtin")
        corpus.verify_snapshot(data.snapshot("crm"), again, "builtin")

    def test_a_fifo_or_linked_fifo_config_is_refused_without_blocking(self):
        repo, sha, _ = self.repo("doc3")
        fifo = os.path.join(self.tmp, "config.fifo")
        os.mkfifo(fifo)
        link = os.path.join(self.tmp, "config-link")
        os.symlink(fifo, link)
        for value in (fifo, link):
            with self.subTest(value=value):
                manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                           "commit": sha, "mode": "full", "config": value}])
                with self.assertRaisesRegex(HarnessError, "config_invalid"):
                    corpus.make_snapshot(self.data, manifest, "doc3")

    def test_a_symlinked_shadow_root_pointing_at_the_source_is_refused(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        corpus.prepare_snapshot(snap, meta, "builtin")
        shadow = os.path.join(self.tmp, "shadow-link")
        os.symlink(repo, shadow)
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.prepare_shadow(snap, shadow, meta, "builtin")
        self.assertFalse(os.path.exists(os.path.join(repo, "bsl-analyzer.toml")))
        self.assertTrue(os.path.islink(shadow))

    def test_a_hardlinked_untracked_config_is_replaced_not_truncated(self):
        repo, sha, _ = self.repo("doc3")
        original = '[source]\nroot = "src/cf"\n\n[analysis]\ndiff_base = "vendor"\n'
        cfg = self.override("doc3", original)
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        target = os.path.join(snap, "bsl-analyzer.toml")
        os.link(cfg, target)
        corpus.prepare_snapshot(snap, meta, "builtin")
        with open(cfg, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), original)
        with open(target, encoding="utf-8") as fh:
            self.assertEqual(fh.read(), meta["variants"]["builtin"]["text"])
        self.assertNotEqual(os.stat(cfg).st_ino, os.stat(target).st_ino)

    def test_a_non_string_config_is_refused_before_opening_a_descriptor(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        fd = os.open(cfg, os.O_RDONLY)
        self.addCleanup(lambda: os.close(fd) if os.path.exists(f"/proc/self/fd/{fd}") else None)
        for value in (fd, True):
            with self.subTest(value=value):
                with self.assertRaisesRegex(HarnessError, "manifest_invalid"):
                    self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                    "commit": sha, "mode": "full", "config": value}])
        os.fstat(fd)
        direct = {"platform_help": {"source": "external", "path": self.help_path},
                  "corpora": {"doc3": {"id": "doc3", "label": "doc3", "source_repo": repo,
                                       "commit": sha, "mode": "full", "config": fd}}}
        with self.assertRaisesRegex(HarnessError, "manifest_invalid"):
            corpus.make_snapshot(self.data, direct, "doc3")
        os.fstat(fd)

    def test_old_metadata_does_not_create_an_untracked_config(self):
        repo, sha, _ = self.repo("doc3")
        cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        legacy = {**meta, "config_origin": {k: v for k, v in meta["config_origin"].items()
                                            if k != "untracked"}}
        with self.assertRaises(FileNotFoundError):
            corpus.prepare_snapshot(snap, legacy, "builtin")
        self.assertFalse(os.path.exists(os.path.join(snap, "bsl-analyzer.toml")))

    def test_each_drift_after_preparation_is_refused(self):
        config = '[source]\nroot = "src"\n\n[analysis]\ndiff_base = "vendor"\n'
        repo, sha, _ = self.repo("erp", config)
        manifest = self.manifest([{"id": "erp", "label": "ERP", "source_repo": repo,
                                   "commit": sha, "mode": "diff", "diff_base_ref": "vendor",
                                   "diff_base_sha": sha}])
        meta = corpus.make_snapshot(self.data, manifest, "erp")
        snap = self.data.snapshot("erp")
        corpus.prepare_snapshot(snap, meta, "help")
        corpus.verify_snapshot(snap, meta, "help")
        # Untracked config bytes.
        doc_repo, doc_sha, _ = self.repo("doc3")
        doc_cfg = self.override("doc3", '[source]\nroot = "src/cf"\n')
        doc_manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": doc_repo,
                                       "commit": doc_sha, "mode": "full", "config": doc_cfg}])
        doc_meta = corpus.make_snapshot(self.data, doc_manifest, "doc3")
        doc_snap = self.data.snapshot("doc3")
        corpus.prepare_snapshot(doc_snap, doc_meta, "builtin")
        with open(os.path.join(doc_snap, "bsl-analyzer.toml"), "a", encoding="utf-8") as fh:
            fh.write("\n# drift\n")
        with self.assertRaisesRegex(HarnessError, "`builtin` variant"):
            corpus.verify_snapshot(doc_snap, doc_meta, "builtin")
        # A tracked sibling, HEAD, diff ref.
        with open(os.path.join(snap, "src", "Модуль.bsl"), "a", encoding="utf-8") as fh:
            fh.write("// x\n")
        with self.assertRaisesRegex(HarnessError, "changed besides the config"):
            corpus.verify_snapshot(snap, meta, "help")
        run_git("commit", "-q", "-am", "x", cwd=snap)
        with self.assertRaisesRegex(HarnessError, "HEAD"):
            corpus.verify_snapshot(snap, meta, "help")

    def test_crm_pin_beats_newer_head_missing_object_and_stale_snapshot(self):
        pin_config = '[source]\nroot = "src/cf"\n\n[analysis]\ndiff_base = "vendor"\n'
        repo, pin_sha, _ = self.repo("crm-pinned", pin_config)
        # Advance source HEAD past the pinned commit.
        with open(os.path.join(repo, "src", "Модуль.bsl"), "a", encoding="utf-8") as fh:
            fh.write("// newer head\n")
        with open(os.path.join(repo, "bsl-analyzer.toml"), "w", encoding="utf-8") as fh:
            fh.write('[source]\nroot = "src/newer"\n')
        run_git("add", "-A", cwd=repo)
        run_git("commit", "-q", "-m", "newer", cwd=repo)
        newer_sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                                   capture_output=True, text=True).stdout.strip()
        self.assertNotEqual(newer_sha, pin_sha)
        manifest = self.manifest([{"id": "crm", "label": "ЦРМ", "source_repo": repo,
                                   "commit": pin_sha, "mode": "full"}])
        meta = corpus.make_snapshot(self.data, manifest, "crm")
        snap = self.data.snapshot("crm")
        self.assertEqual(meta["commit"], pin_sha)
        self.assertEqual(common.git("rev-parse", "HEAD", cwd=snap), pin_sha)
        self.assertIn('root = "src/cf"', meta["variants"]["builtin"]["text"])
        self.assertNotIn("src/newer", meta["variants"]["builtin"]["text"])
        # An existing snapshot at another commit is refused instead of switching HEAD.
        run_git("checkout", "-q", "--detach", newer_sha, cwd=snap)
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.make_snapshot(self.data, manifest, "crm")
        # A manifest commit absent from the source repository fails checkout.
        missing_data = common.Data(os.path.join(self.tmp, "data-missing-pin"))
        missing_manifest = self.manifest([{"id": "crm", "label": "ЦРМ", "source_repo": repo,
                                           "commit": "f" * 40, "mode": "full"}])
        with self.assertRaisesRegex(HarnessError, "git_failed"):
            corpus.make_snapshot(missing_data, missing_manifest, "crm")

    def test_verify_snapshot_refuses_symlinked_untracked_config(self):
        repo, sha, _ = self.repo("doc3-link-verify")
        cfg = self.override("doc3-link-verify", '[source]\nroot = "src/cf"\n')
        manifest = self.manifest([{"id": "doc3", "label": "doc3", "source_repo": repo,
                                   "commit": sha, "mode": "full", "config": cfg}])
        meta = corpus.make_snapshot(self.data, manifest, "doc3")
        snap = self.data.snapshot("doc3")
        corpus.prepare_snapshot(snap, meta, "builtin")
        copied = os.path.join(self.tmp, "copied-builtin.toml")
        shutil.move(os.path.join(snap, "bsl-analyzer.toml"), copied)
        os.symlink(copied, os.path.join(snap, "bsl-analyzer.toml"))
        with self.assertRaisesRegex(HarnessError, "snapshot_mismatch"):
            corpus.verify_snapshot(snap, meta, "builtin")

if __name__ == "__main__":
    unittest.main()
