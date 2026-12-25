"""Что останавливает выпуск, а что нет. Без сервера и сети: python -m unittest discover tests/release_scan"""

from __future__ import annotations

import argparse
import contextlib
import copy
import http.client
import io
import json
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
from pathlib import Path
from typing import Any
from unittest import mock

import scan
from bslmap import checks, debugger, http_checks, index_checks, lsp, release, report, rules
from bslmap.effects import BASE
from bslmap.lab import Answer, Lab, fields, panicked
from bslmap.server import Down, Server, clean_env


def check(cid: str, status: str = "pass", **kw) -> dict:
    return {"id": cid, "title": cid, "status": status, "tool": None, "param": None, "area": "answer", "sev": "major", "cause": cid, "actual": "", **kw}


def rep(version: str, *checks: dict) -> dict:
    schema = {"t": {"description": "", "required": ["q"], "params": {p: {"type": "string", "description": "", "enum": []} for p in ("q", "tz")}}}
    answer = {"tool": "t", "args": {}, "answer": "{}", "fields": ["rows", "rows[].line", "rows[].path"]}
    return {"version": version, "calls": 1, "seconds": 1, "checks": [check("server.alive"), *checks], "schema": schema, "answers": {"t {}": answer}}


DEBUG = ("action", "auto_attach", "condition", "config_root", "direction", "expression", "extensions", "host", "infobase", "line", "max_output_tokens", "module", "port", "stack_level", "target", "timeout_secs")
CRASH = dict(status="fail", cause="scanner-crash", actual="AttributeError")


def outcome(old: dict, *runs: dict) -> tuple[int, dict, str]:
    """Весь путь scan.main без сервера: код, отчёт и напечатанное. Лишний или недостающий прогон - ошибка."""
    out, kept = io.TextIOWrapper(io.BytesIO(), encoding="utf-8"), []
    with mock.patch.object(sys, "argv", ["scan.py", "--release", "1.1.0"]), mock.patch.object(scan.signal, "signal"), mock.patch.object(release, "get", return_value=(None, None)), \
            mock.patch.object(scan, "scan", side_effect=[copy.deepcopy(r) for r in runs]) as scans, mock.patch.object(scan, "previous", return_value=copy.deepcopy(old)), \
            mock.patch.object(scan, "save", side_effect=lambda r, *_: kept.append(r) or []), mock.patch.object(sys, "stdout", out), mock.patch.object(sys, "stderr", io.TextIOWrapper(io.BytesIO())):
        code = scan.main()
    out.flush()
    assert scans.call_count == len(runs), f"прогонов {scans.call_count}, а нужно {len(runs)}"
    return code, kept[0], out.buffer.getvalue().decode("utf-8")


class Stops(unittest.TestCase):
    def setUp(self) -> None:
        self.old = rep("1.0.0", check("a"), check("b"), check("t.tz.type", tool="t", param="tz"))
        self.new = copy.deepcopy(self.old)
        self.new["version"] = "1.1.0-local"

    def why(self, accept: tuple = ()) -> dict:
        return scan.stops(self.new, self.old, report.compare(self.new, self.old), list(accept))[1]

    def drop(self, cid: str) -> None:
        self.new["checks"] = [c for c in self.new["checks"] if c["id"] != cid]

    def test_same(self) -> None:
        self.assertEqual(self.why(), {})

    def test_regressed(self) -> None:
        self.new["checks"][1]["status"] = "fail"
        self.assertEqual(set(self.why()), {"a"})

    def test_old_failure_does_not_stop(self) -> None:
        for r in (self.old, self.new):
            r["checks"][1]["status"] = "fail"
        self.assertEqual(self.why(), {})

    def test_vanished(self) -> None:
        self.drop("b")
        self.assertEqual(set(self.why()), {"b"})

    def test_param_gone_is_named_once(self) -> None:
        del self.new["schema"]["t"]["params"]["tz"]
        self.drop("t.tz.type")
        self.assertEqual(set(self.why()), {"schema.t.tz"})

    def test_type_and_required(self) -> None:
        self.new["schema"]["t"]["params"]["tz"]["type"] = "integer"
        self.new["schema"]["t"]["required"].append("tz")
        self.assertEqual(self.why(), {"schema.t.tz": "изменилось: тип; стал обязательным"})

    def test_requirement_lifted_does_not_stop(self) -> None:
        self.old["checks"].append(check("t.q.required", tool="t", param="q"))
        self.new["schema"]["t"]["required"] = []
        self.assertEqual(self.why(), {})

    def test_enum(self) -> None:
        was, now = (r["schema"]["t"]["params"]["tz"] for r in (self.old, self.new))
        was["enum"], now["enum"] = ["a", "b"], ["a", "b", "c"]
        self.assertEqual(self.why(), {}, "новое значение никому не мешает")
        now["enum"] = ["a"]
        self.assertEqual(self.why(), {"schema.t.tz": "больше не принимает: b"})

    def test_server_did_not_start_is_named_alone(self) -> None:
        self.old["checks"].append(check("server.start"))
        self.new.update(schema={}, checks=[check("server.start", "fail")])
        down, why = scan.stops(self.new, self.old, report.compare(self.new, self.old), [])
        self.assertEqual((down, why), (["server.start"], {}))

    def test_new_requirement_explains_lost_checks(self) -> None:
        self.new["schema"]["t"]["required"].append("tz")
        self.old["checks"].append(check("t.q.type", tool="t", param="q"))
        self.assertEqual(set(self.why()), {"schema.t.tz"})

    def test_tool_gone(self) -> None:
        self.new["schema"] = {}
        self.drop("t.tz.type")
        self.assertEqual(set(self.why()), {"schema.t"})

    def test_new_optional_param_does_not_stop(self) -> None:
        self.new["schema"]["t"]["params"]["extra"] = {"type": "string", "description": "", "enum": []}
        self.assertEqual(self.why(), {})

    def test_field_gone(self) -> None:
        self.new["answers"]["t {}"]["fields"] = ["rows", "rows[].path"]
        self.assertEqual(set(self.why()), {"field.t.rows[].line"})
        self.new["answers"]["t {}"]["fields"] = ["items"]
        self.assertEqual(set(self.why()), {"field.t.rows"})

    def test_all_fields_gone(self) -> None:
        self.new["answers"]["t {}"]["fields"] = []
        self.assertEqual(set(self.why()), {"field.t.rows"})

    def test_failed_answer_has_no_fields(self) -> None:
        self.new["answers"]["t {}"]["fields"] = None
        self.assertEqual(self.why(), {})

    def test_check_broken_by_answer(self) -> None:
        self.new["checks"].append(check("scanner.crash.f.1", **CRASH))
        self.assertEqual(set(self.why()), {"scanner.crash.f.1"})
        self.old["checks"].append(check("scanner.crash.f.1", **CRASH))
        self.assertEqual(self.why(), {}, "сломана и на прошлой версии: дело в сканере")

    def test_check_broken_without_baseline(self) -> None:
        self.new["checks"].append(check("scanner.crash.f.1", **CRASH))
        self.assertEqual(scan.stops(self.new, None, None, []), ([], {}))

    def test_source_parser_does_not_stop(self) -> None:
        self.new["checks"].append(check("scanner.crash.f.1", **CRASH, area="source"))
        self.assertEqual(self.why(), {})

    def test_speed_and_source_do_not_stop(self) -> None:
        for area in report.QUIET:
            for r, status in ((self.old, "pass"), (self.new, "fail")):
                r["checks"].append(check(area, status, area=area))
        self.assertEqual(self.why(), {})
        self.new["checks"] = self.new["checks"][:-2]
        self.assertEqual(self.why(), {}, "и когда проверка не выполнилась")

    def test_rule_went_silent(self) -> None:
        self.old["checks"].append(check("rule.X.пример", area="rule"))
        self.new["checks"].append(check("rule.X.пример", "skip", area="rule", call={"tool": "diagnostics", "args": {}}))
        self.assertEqual(self.why(), {"rule.X.пример": "работало и перестало"})

    def test_rule_without_example_does_not_stop(self) -> None:
        self.old["checks"].append(check("rule.X.пример", area="rule"))
        self.new["checks"].append(check("rule.X.пример", "skip", area="rule"))
        self.assertEqual(self.why(), {})
        self.assertIn("Правила, у которых пропал пример, поэтому они больше не проверяются: 1. X", report.summary(self.new, report.compare(self.new, self.old)))

    def test_examples_gone_from_many_rules(self) -> None:
        for r in (self.old, self.new):
            r["checks"].append(check("rules.examples", area="rule"))
        for n, want in ((10, set()), (11, {"rules.examples"})):
            for r, status in ((self.old, "pass"), (self.new, "skip")):
                r["checks"] = [c for c in r["checks"] if not c["id"].startswith("rule.")] + [check(f"rule.R{k}.{x}", status, area="rule") for k in range(n) for x in ("верный", "пример")]
            self.assertEqual(set(self.why()), want)

    def test_rule_gone_is_named_once(self) -> None:
        self.old["checks"] += [check(f"rule.X.{part}", area="rule") for part in ("есть", "пример", "верный")]
        self.assertEqual(set(self.why()), {"rule.X.есть"})

    def test_accepted(self) -> None:
        del self.new["schema"]["t"]["params"]["tz"]
        self.drop("t.tz.type")
        entry = {"id": "schema.t.tz", "baseline": "1.0.0", "reason": "не нужен"}
        self.assertEqual(self.why((entry,)), {})
        self.assertEqual(self.new["verdict"]["accepted"], {"schema.t.tz": "не нужен"})
        self.assertEqual(set(self.why(({**entry, "baseline": "0.9.0"},))), {"schema.t.tz"}, "запись для другой версии")


class TwoRuns(unittest.TestCase):
    def test_flaky_is_marked_and_not_fixed(self) -> None:
        old = rep("1.0.0", check("a"), check("b", "fail"))
        one, two = rep("1.1.0", check("a", "fail"), check("b", "fail")), rep("1.1.0", check("a"), check("b"))
        report.confirm(one, two, old)
        self.assertEqual({c["id"] for c in one["checks"] if c.get("flaky")}, {"a", "b"})
        diff = report.compare(one, old)
        self.assertEqual((diff["regressed"], diff["fixed"]), ([], []))

    def test_skip_does_not_excuse(self) -> None:
        one, two = rep("1.1.0", check("a", "fail")), rep("1.1.0", check("a", "skip"))
        report.confirm(one, two, rep("1.0.0", check("a")))
        self.assertEqual(one["checks"][0]["status"], "fail")

    def test_answer_failed_once_takes_fields_from_second_run(self) -> None:
        for first, second, want in ((None, ["a"], ["a"]), (["a"], ["b"], ["a", "b"]), (None, None, None)):
            one, two = rep("1.1.0"), rep("1.1.0")
            one["answers"]["t {}"]["fields"], two["answers"]["t {}"]["fields"] = first, second
            report.confirm(one, two, rep("1.0.0"))
            self.assertEqual(one["answers"]["t {}"]["fields"], want)

    def test_broken_once_takes_checks_from_second_run(self) -> None:
        old = rep("1.0.0", check("a"), check("b"))
        one, two = rep("1.1.0", check("scanner.crash.f.1", **CRASH)), rep("1.1.0", check("a"), check("b"))
        report.confirm(one, two, old)
        self.assertEqual(scan.stops(one, old, report.compare(one, old), [])[1], {})

    def test_skipped_then_failed(self) -> None:
        """После сбоя шага следующие пропускаются. Шаг, который не прошёл ни в одном прогоне, - сбой."""
        old = rep("1.0.0", check("a"), check("b"))
        one, two = rep("1.1.0", check("a", "fail"), check("b", "skip")), rep("1.1.0", check("a"), check("b", "fail"))
        report.confirm(one, two, old)
        self.assertEqual(set(scan.stops(one, old, report.compare(one, old), [])[1]), {"b"})

    def test_failed_only_in_second_run_is_unstable(self) -> None:
        one, two = rep("1.1.0", check("a", "fail"), check("b")), rep("1.1.0", check("a"), check("b", "fail"))
        report.confirm(one, two, rep("1.0.0", check("a"), check("b")))
        self.assertEqual([c["id"] for c in one["checks"] if c.get("flaky")], ["a", "b"])

    def test_tools_list_failed_once(self) -> None:
        old, one, two = rep("1.0.0"), rep("1.1.0", check("a", "fail")), rep("1.1.0", check("a"))
        one["schema"] = {}
        report.confirm(one, two, old)
        self.assertEqual(scan.stops(one, old, report.compare(one, old), [])[1], {})

    def test_same_failure_in_both_is_named(self) -> None:
        self.assertEqual(report.blocked(rep("1.0.0", check("a", "fail"), check("cli.contract"))), [])
        for cid in ("cli.rules_export", "outline.answers"):
            self.assertEqual(report.blocked(rep("1.0.0", check(cid, "fail"))), [cid])
            both = [rep(v, check(cid, "fail")) for v in ("1.1.0", "1.0.0")]
            with self.subTest(cid), mock.patch.object(sys, "argv", ["scan.py", "--release", "1.1.0"]), mock.patch.object(scan.signal, "signal"), mock.patch.object(release, "get", return_value=(None, None)), \
                    mock.patch.object(scan, "scan", return_value=both[0]), mock.patch.object(scan, "previous", return_value=both[1]), mock.patch.object(scan, "save", return_value=[]), \
                    mock.patch.object(sys, "stdout", io.TextIOWrapper(io.BytesIO())), mock.patch.object(sys, "stderr", io.TextIOWrapper(io.BytesIO())):
                self.assertEqual(scan.main(), 3)

    def test_broken_twice_at_different_lines(self) -> None:
        old = rep("1.0.0", check("a"))
        for second, want in (("scanner.crash.f.norm.2", {"scanner.crash.f.settle.1"}), ("scanner.crash.g.settle.1", set())):
            one, two = rep("1.1.0", check("a"), check("scanner.crash.f.settle.1", **CRASH)), rep("1.1.0", check("a"), check(second, **CRASH))
            report.confirm(one, two, old)
            self.assertEqual(set(scan.stops(one, old, report.compare(one, old), [])[1]), want)

    def test_accepted_failure_is_not_an_old_one(self) -> None:
        r = rep("1.1.0", check("cli.contract", "fail"))
        r["verdict"] = {"accepted": {"cli.contract": "намеренно"}}
        self.assertEqual(report.blocked(r), [])

    def test_read_of_a_deleted_file_is_not_counted(self) -> None:
        gone = "thread 'tokio-rt-worker' (7) panicked at crates/base-db/src/queries.rs:312:13:\nfile_text: cannot read \"a.xml\" for FileId(92)\nnote: run with\n"
        self.assertEqual(panicked(gone), [])
        self.assertEqual([x[:8] for x in panicked(gone + "thread 'main' panicked at a.rs:1:\nboom\n")], ["thread '"])

    def test_crash_of_separate_process_stays(self) -> None:
        old, crash = rep("1.0.0", check("cache.a")), check("cache.a", "fail", crash=True)
        for one, two in ((crash, check("cache.a")), (check("cache.a"), crash), (check("cache.a", "skip"), crash)):
            new = rep("1.1.0", dict(one))
            report.confirm(new, rep("1.1.0", dict(two)), old)
            with self.subTest(one["status"]):
                self.assertEqual((scan.stops(new, old, report.compare(new, old), [])[1], "flaky" in new["checks"][1]), ({"cache.a": "работало и перестало"}, False))

    def test_server_crash_stays(self) -> None:
        old, full, cut = rep("1.0.0", check("a")), rep("1.1.0", check("a")), rep("1.1.0")
        cut["checks"][0]["status"] = "fail"
        report.crashed(full, cut)
        down, why = scan.stops(full, old, report.compare(full, old), [])
        self.assertEqual((down, why), (["server.alive"], {}))

    def test_both_versions_crashed(self) -> None:
        """Прошлая версия упала так же: сборка всё равно не проверена, публиковать её нельзя."""
        for cid in report.SERVER:
            old, new = (rep(v, check(cid, "fail")) for v in ("1.0.0", "1.1.0"))
            with self.subTest(cid):
                self.assertIn(cid, scan.stops(new, old, report.compare(new, old), [])[0])

    def test_cut_report_is_noticed(self) -> None:
        self.assertEqual(report.cut(rep("1.0.0", check("a", "fail"), check("scanner.crash.f.1", **CRASH, area="source"))), [])
        for c in (check("server.start", "fail"), check("scanner.crash.f.1", **CRASH)):
            self.assertEqual(report.cut(rep("1.0.0", c)), [c["title"]])


class OnceOrTwice(unittest.TestCase):
    """Останавливает только то, что случилось в обоих прогонах. Разовое названо нестабильным и видно в сводке."""

    def setUp(self) -> None:
        self.old = rep("1.0.0", check("a"), *(check(i, area="tool", tool=i.replace(".", " ")) for i in ("cli.contract", "lsp.hover", "http.call")), check("t.tz.effect", tool="t", param="tz", area="param"))
        self.good = {**copy.deepcopy(self.old), "version": "1.1.0"}

    def spoiled(self, change: Any) -> dict:
        out = copy.deepcopy(self.good)
        change(out)
        return out

    def once_or_twice(self, cid: str, change: Any) -> None:
        bad, other = self.spoiled(change), self.spoiled(lambda r: r["checks"][1].update(status="fail"))
        for title, runs in (("плохой, хороший", (bad, self.good)), ("хороший, плохой", (other, bad))):  # во втором случае повтор начался из-за другой проверки
            with self.subTest(cid, runs=title):
                code, kept, text = outcome(self.old, *runs)
                self.assertEqual(code, 0, text)
                self.assertIn("Нестабильно", text)
                self.assertIn(cid, {c["id"] for c in kept["checks"] if c.get("flaky")} | set(kept.get("unstable", ())))
        with self.subTest(cid, runs="плохой, плохой"):
            code, kept, _ = outcome(self.old, bad, bad)
            self.assertEqual((code, set(kept["verdict"]["stops"])), (1, {cid}))

    def test_schema(self) -> None:
        params = lambda r: r["schema"]["t"]["params"]  # noqa: E731
        self.old["schema"]["t"]["params"]["q"]["enum"] = ["a", "b"]
        self.good["schema"]["t"]["params"]["q"]["enum"] = ["a", "b"]
        self.once_or_twice("schema.t.tz", lambda r: params(r).pop("tz"))
        self.once_or_twice("schema.t.tz", lambda r: params(r)["tz"].update(type="integer"))
        self.once_or_twice("schema.t.q", lambda r: params(r)["q"].update(enum=["a"]))
        self.once_or_twice("schema.t.tz", lambda r: r["schema"]["t"]["required"].append("tz"))
        self.once_or_twice("schema.t.new", lambda r: (params(r).update(new=copy.deepcopy(params(r)["tz"])), r["schema"]["t"]["required"].append("new")))
        self.once_or_twice("schema.t", lambda r: r.update(schema={}))

    def test_param_and_its_check_are_gone_together(self) -> None:
        self.once_or_twice("schema.t.tz", lambda r: (r["schema"]["t"]["params"].pop("tz"), r["checks"].pop(next(n for n, c in enumerate(r["checks"]) if c["id"] == "t.tz.effect"))))

    def test_different_params_lost_in_each_run(self) -> None:
        """В каждом прогоне пропал свой параметр: ни одна пропажа не подтвердилась."""
        one, two = (self.spoiled(lambda r, p=p: r["schema"]["t"]["params"].pop(p)) for p in ("q", "tz"))
        code, kept, text = outcome(self.old, one, two)
        self.assertEqual((code, set(kept["unstable"])), (0, {"schema.t.q", "schema.t.tz"}), text)

    def test_param_is_never_right(self) -> None:
        """Сломан в обоих прогонах, но по-разному: верного ответа не было ни разу."""
        one = self.spoiled(lambda r: r["schema"]["t"]["params"]["tz"].update(type="integer"))
        for change in (lambda r: r["schema"]["t"]["params"].pop("tz"), lambda r: r.update(schema={})):
            for runs in ((one, self.spoiled(change)), (self.spoiled(change), one)):
                self.assertEqual(outcome(self.old, *runs)[0], 1)

    def test_field(self) -> None:
        self.once_or_twice("field.t.rows[].line", lambda r: r["answers"]["t {}"].update(fields=["rows", "rows[].path"]))

    def test_checks_of_every_client(self) -> None:
        """MCP, командная строка, LSP и HTTP: проверка не прошла, пропущена или не выполнилась."""
        for cid in ("t.tz.effect", "cli.contract", "lsp.hover", "http.call"):
            place = next(n for n, c in enumerate(self.good["checks"]) if c["id"] == cid)
            for status in ("fail", "skip"):
                self.once_or_twice(cid, lambda r: r["checks"][place].update(status=status))
            self.once_or_twice(cid, lambda r: r["checks"].pop(place))

    def test_rule(self) -> None:
        silent = dict(status="skip", call={"tool": "diagnostics", "args": {}})
        for r in (self.old, self.good):
            r["checks"] += [check(f"rule.X.{part}", area="rule") for part in ("есть", "пример")]
        self.once_or_twice("rule.X.пример", lambda r: r["checks"][-1].update(silent))
        self.once_or_twice("rule.X.есть", lambda r: r.update(checks=r["checks"][:-2]))

    def test_examples_of_rules(self) -> None:
        for r in (self.old, self.good):
            r["checks"] += [check("rules.examples", area="rule"), *(check(f"rule.R{k}.пример", area="rule") for k in range(11))]
        self.once_or_twice("rules.examples", lambda r: [c.update(status="skip") for c in r["checks"][-11:]])

    def test_skipped(self) -> None:
        """Проверка параметра исчезла из сканера: прошла -> пропущена."""
        def status(r: dict) -> dict:
            return next(c for c in r["checks"] if c["id"] == "t.tz.effect")
        skip = self.spoiled(lambda r: status(r).update(status="skip", cause="no-check"))
        code, kept, text = outcome(self.old, skip, skip)
        self.assertEqual((code, kept["verdict"]["stops"]), (1, {"t.tz.effect": "проверка раньше проходила, а теперь пропущена"}))
        code, kept, text = outcome(self.old, skip, self.good)
        self.assertEqual((code, status(kept)["status"], status(kept)["flaky"]), (0, "pass", True), text)

    def test_skip_that_does_not_stop(self) -> None:
        extra = check("t.extra.effect", "skip", tool="t", param="extra", area="param")
        new = self.spoiled(lambda r: (r["schema"]["t"]["params"].update(extra=r["schema"]["t"]["params"]["tz"]), r["checks"].append(extra)))
        self.assertEqual(outcome(self.old, new)[0], 0, "новый параметр, проверки ещё не было")
        gone = self.spoiled(lambda r: (r["schema"]["t"]["params"]["tz"].update(type="integer"), r["checks"][-1].update(status="skip")))
        self.assertEqual(set(outcome(self.old, gone, gone)[1]["verdict"]["stops"]), {"schema.t.tz"}, "причина уже названа в схеме")
        for area in report.QUIET:
            self.old["checks"].append(check(area, area=area))
            self.assertEqual(outcome(self.old, self.spoiled(lambda r: r["checks"].append(check(area, "skip", area=area))))[0], 0)


class Gaps(unittest.TestCase):
    def test_reason_of_code_3_is_saved(self) -> None:
        """Причина кода 3 лежит в summary.txt, а не только в журнале."""
        code, kept, _ = outcome(rep("1.0.0", check("a"), check("server.start", "fail")), rep("1.1.0", check("a"), check("server.start")))
        self.assertEqual(code, 3)
        self.assertIn("Проверено не всё: Отчёт прошлой версии 1.0.0 неполный", report.summary(kept, None))


class SelfCheck(unittest.TestCase):
    """Сканер не заметил порчу данных или пустую проверку: такому отчёту верить нельзя, чей бы он ни был."""

    IDS = ("scanner.damage", "scanner.effects")

    def blind(self, cid: str, status: str = "fail") -> dict:
        return check(cid, status, cause="scanner", area="source", actual="порча не замечена")

    def test_failed_in_either_version(self) -> None:
        for cid in self.IDS:
            for old, new, want in (("fail", "pass", 3), ("pass", "fail", 3), ("pass", "pass", 0)):
                with self.subTest(cid, old=old, new=new):
                    code, kept, _ = outcome(rep("1.0.0", self.blind(cid, old)), *[rep("1.1.0", self.blind(cid, new))] * (2 if new == "fail" else 1))
                    self.assertEqual((code, report.summary(kept, None).count("\nПроверено не всё: ")), (want, 1 if want else 0))

    def test_is_not_a_regression(self) -> None:
        """Не прошла только у новой версии: сравнение неполное, но в программе ничего не отвалилось. Удачный повтор снимает и это."""
        for cid in self.IDS:
            old, bad, good = rep("1.0.0", self.blind(cid, "pass")), rep("1.1.0", self.blind(cid)), rep("1.1.0", self.blind(cid, "pass"))
            with self.subTest(cid):
                code, kept, text = outcome(old, bad, bad)
                self.assertEqual((code, report.compare(kept, old)["regressed"]), (3, []), "заголовок карты строится по этому списку")
                self.assertIn("\nПроверено не всё: Не прошла самопроверка сканера: ", text)
                self.assertIn("отвалилось 0, новые сбои 0", text)
                self.assertNotIn("  отвалилось  ", text)
                self.assertEqual(outcome(old, bad, good)[0], 0)

    def test_saved_report_is_replaced(self) -> None:
        for cid in self.IDS:
            for again in ([rep("1.0.0", self.blind(cid)), rep("1.0.0", self.blind(cid, "pass"))], [rep("1.0.0", self.blind(cid))] * 2):
                with self.subTest(cid), tempfile.TemporaryDirectory() as tmp, mock.patch.object(scan, "scan", side_effect=again) as run, mock.patch.object(scan, "save"), \
                        mock.patch.object(release, "get", return_value=(None, None)):
                    Path(tmp, "1.0.0").mkdir()
                    Path(tmp, "1.0.0", "report.json").write_text(json.dumps(rep("1.0.0", self.blind(cid))), encoding="utf-8")
                    self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), again[-1])
                    self.assertEqual(run.call_count, 2)

    def test_reason_is_on_the_map(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            report.html({**rep("1.1.0"), "static": {}, "version_line": "", "platform": "", "date": "", "gaps": ["прошлый выпуск не скачался"]}, None, Path(tmp, "map.html"))
            self.assertIn('"gaps":["прошлый выпуск не скачался"]', Path(tmp, "map.html").read_text(encoding="utf-8"))


class Fields(unittest.TestCase):
    """Одинаковые вызовы сравниваются вместе: поле живо, пока оно есть хотя бы в одном ответе инструмента."""

    def lost(self, was: list, now: list) -> list[str]:
        old, new = rep("1.0.0"), rep("1.1.0")
        for r, answers in ((old, was), (new, now)):
            r["answers"] = {f't {{"k": {n}}}': {"tool": "t", "args": {"k": n}, "stand": "dump", "answer": str(f), "fields": f} for n, f in enumerate(answers)}
        return [f["id"] for f in report.compare(new, old)["fields"]]

    def test_moved_to_another_answer(self) -> None:
        self.assertEqual(self.lost([["a"], []], [[], ["a"]]), [])
        self.assertEqual(self.lost([[], ["a"]], [["a"], []]), [])

    def test_gone_from_both(self) -> None:
        self.assertEqual(self.lost([["a"], []], [[], []]), ["field.t.a"])
        self.assertEqual(self.lost([["a"], ["a"]], [["b"], []]), ["field.t.a"])

    def test_no_answer_is_not_an_empty_one(self) -> None:
        self.assertEqual(self.lost([["a"], None], [[], ["a"]]), ["field.t.a"], "второго ответа раньше не было: сравнивать его не с чем")
        self.assertEqual(self.lost([["a"], []], [None, []]), [], "ответа нет: полей из него не посчитать")


class ForeignAnswer(unittest.TestCase):
    """Удачный ответ, но не на тот вопрос: проверки обязаны это заметить."""

    def lab(self, text: str) -> Lab:
        lab = Lab(None, [])
        lab.schema = {u: {"description": "", "params": {}, "required": []} for u in BASE} | {"debug": {"description": "", "params": dict.fromkeys(DEBUG, {}), "required": ["action"]}}
        lab.call = lambda stand, unit, args=None, **_: Answer(stand, unit, args, {"kind": "ok", "text": text, "sc": None, "ms": 1}, [])  # type: ignore[method-assign]
        return lab

    def test_base_calls(self) -> None:
        lab = self.lab(json.dumps({"id": "method/common/Другой/Метод", "name": "Другой"}, ensure_ascii=False))
        for unit in BASE:
            checks.base(lab, unit)
        self.assertEqual([c["id"] for c in lab.checks if c["status"] == "pass" and c["id"].endswith(".answers")], [])

    def test_debugger(self) -> None:
        lab, fake = self.lab("Готово"), debugger.FakeDebug()
        try:
            debugger.steps(lab, fake, Path("."))
        finally:
            fake.close()
        self.assertEqual([c["id"] for c in lab.checks if c["status"] != "fail"], [])
        self.assertEqual({c["param"] for c in lab.checks if c["id"].endswith(".effect")}, set(DEBUG))

    def test_password(self) -> None:
        """Совет проверить пароль - не утечка, а сам пароль - утечка."""
        for text, status in (("401: проверьте имя и пароль", "pass"), (f"401: Администратор:{checks.PASSWORD}", "fail")):
            lab = self.lab(text)
            lab.stands["faults"] = mock.Mock(alive=True)
            checks.faults(lab)
            self.assertEqual([c["status"] for c in lab.checks if c["id"] == "live.password"], [status])

    def test_escaped_pipe(self) -> None:
        for cell, status in (("Кресло \\| офисное", "pass"), ("Кресло | офисное", "fail")):
            lab = self.lab(f"| Наименование | Количество |\n|---|---|\n| {cell} | 2 |")
            checks.live(lab)
            self.assertEqual([c["status"] for c in lab.checks if c["id"] == "live.table"], [status])

    def test_param_without_check_is_shown(self) -> None:
        lab = self.lab("Готово")
        lab.schema = {"debug": {"description": "", "params": {"host": {}, "new": {}}, "required": []}}
        lab.add("debug.host.effect", "host действует", False)
        checks.unchecked(lab)
        self.assertEqual([c["id"] for c in lab.checks if c["status"] == "skip"], ["debug.new.effect"])
        lab.checks.clear()
        lab.fallen.append("сервер завершился")
        checks.unchecked(lab)
        self.assertEqual(lab.checks, [], "проверка есть, до неё не дошло")


class Summary(unittest.TestCase):
    def test_names_every_reason(self) -> None:
        old, new = rep("1.0.0", check("a", tool="t"), check("b"), check("c")), rep("1.1.0", check("a", "fail", tool="t"), check("c", flaky=True))
        diff = report.compare(new, old)
        scan.stops(new, old, diff, [{"id": "b", "baseline": "1.0.0", "reason": "убрана"}])
        new["unstable"] = {"schema.t.tz": "параметр убран"}
        text = report.summary(new, diff)
        for part in ("отвалилось  t: 1", "Принято намеренно  b: убрана", "Нестабильно, прошли только в одном прогоне из двух: 2. schema.t.tz (параметр убран), c"):
            self.assertIn(part, text)
        scan.stops(new, old, diff, [])
        self.assertIn("  b: проверка раньше проходила", report.summary(new, diff))


class Shape(unittest.TestCase):
    def shape(self, text: str, kind: str = "ok") -> list[str]:
        return Answer("dump", "t", {}, {"kind": kind, "text": text, "sc": None, "ms": 0}, []).shape()

    def test_json(self) -> None:
        self.assertEqual(fields({"forms": ["a"], "rows": [{"a": 1}, {"b": {"c": None}}], "Имя склада": 1}), {"forms", "forms[]", "rows", "rows[]", "rows[].a", "rows[].b", "rows[].b.c", "*"})
        self.assertEqual(self.shape('{"name": "x"}'), ["name"])

    def test_markdown(self) -> None:
        text = "# `Заказ`\n\n## Реквизиты (3)\n- **Склад**\n\n| Имя | Тип |\n|---|---|\n| Код | Строка |\n\n```\n## не раздел\n```"
        self.assertEqual(self.shape(text), ["пункты списков", "раздел «Реквизиты»", "столбец «Имя»", "столбец «Тип»", "строки таблиц", "текст после первой строки"])

    def test_refusal_has_no_shape(self) -> None:
        self.assertIsNone(self.shape("## Не выполнено", "refusal"))

    def test_nothing_fitted(self) -> None:
        """Карточка не поместилась: полей, которые есть только у такого ответа, в следующем выпуске может не быть."""
        said = lambda o: Answer("dump", "t", {}, {"kind": "ok", "text": "Не поместилось", "sc": {"name": "Склады", "object": o, "truncated": True}, "ms": 0}, []).shape()  # noqa: E731
        self.assertIsNone(said(None))
        self.assertIn("object.uuid", said({"uuid": "1"}))

    def test_object_name_is_data(self) -> None:
        self.assertIn("раздел «*»", self.shape("## Справочник.Склады\n- Продажи"))

    def test_emptied_list_is_lost(self) -> None:
        """Форма ответа цела, а содержимого нет."""
        def lost(was: str, now: str) -> list[str]:
            old, new = rep("1.0.0"), rep("1.1.0")
            old["answers"]["t {}"]["fields"], new["answers"]["t {}"]["fields"] = self.shape(was), self.shape(now)
            return [f["field"] for f in report.compare(new, old)["fields"]]
        self.assertEqual(lost('{"kinds": ["a"]}', '{"kinds": []}'), ["kinds[]"])
        self.assertEqual(lost('{"rows": [{"a": 1}]}', '{"rows": []}'), ["rows[]"], "вложенное отдельно не называем")
        self.assertEqual(lost("| Имя |\n|---|\n| Код |", "| Имя |\n|---|\n"), ["строки таблиц"])
        self.assertEqual(lost("# Итог\n- Код", "# Итог"), ["пункты списков", "текст после первой строки"])
        self.assertEqual(lost('{"incomplete_reasons": ["a"], "dropped": ["b"]}', '{"incomplete_reasons": [], "dropped": []}'), [], "стало полнее")


class Processes(unittest.TestCase):
    ANSWER = "for line in sys.stdin:\n    m = json.loads(line)\n    if m.get('method') == 'initialize': print(json.dumps({'id': m['id'], 'result': {}}), flush=True)\n"

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.ws = Path(folder.name)

    def program(self, body: str) -> list[str]:
        path = self.ws / "server.py"
        path.write_text(f"import json, sys, time\n{body}", encoding="utf-8")
        return [str(path)]

    def test_hung_server_is_stopped(self) -> None:
        with Server(Path(sys.executable), self.program(self.ANSWER), self.ws / "home") as sv:
            self.assertEqual(sv.call("t", {}, 0.2)["kind"], "timeout")
            self.assertTrue(sv.alive, "один долгий ответ ещё не зависание")
            sv.call("t", {}, 0.2)
            sv.proc.wait(5)
            self.assertEqual(sv.call("t", {}, 30)["kind"], "dead")

    def test_no_answer_to_last_call(self) -> None:
        lab = Lab(None, [])
        own = lab.child()
        own.start("dump", Path(sys.executable), self.program(self.ANSWER), self.ws / "h").call("t", {}, 0.2)
        own.close()
        self.assertIn("нет ответа", lab.fallen[0])

    def test_notifications_are_not_an_answer(self) -> None:
        with Server(Path(sys.executable), self.program(self.ANSWER + "    else:\n        while True: print('{}', flush=True)\n"), self.ws / "home") as sv:
            self.assertEqual(sv.call("t", {}, 0.5)["kind"], "timeout")
            sv.proc.kill()

    def test_closed_output_is_a_crash(self) -> None:
        with Server(Path(sys.executable), self.program(self.ANSWER + "    else:\n        import os; os.close(1); time.sleep(60)\n"), self.ws / "home") as sv:
            self.assertEqual(sv.call("t", {}, 30)["kind"], "dead")

    def test_time_is_over(self) -> None:
        with Server(Path(sys.executable), self.program(self.ANSWER), self.ws / "home") as sv, mock.patch.object(Server, "until", 0):
            self.assertEqual(sv.call("t", {}, 30)["kind"], "timeout")
            self.assertIn("время прогона вышло", sv.tail())

    def test_every_answer_in_time_but_the_run_is_too_long(self) -> None:
        for until, fallen in ((0, 1), (float("inf"), 0)):
            lab = Lab(None, [])
            with self.subTest(until=until), mock.patch.object(Server, "until", until):
                index_checks.protocol(lab)
            self.assertEqual(len(lab.fallen), fallen)

    def test_not_an_object_is_junk(self) -> None:
        with Server(Path(sys.executable), self.program("print('[1]', flush=True)\nprint('text', flush=True)\n" + self.ANSWER), self.ws / "home") as sv:
            self.assertEqual((len(sv.junk), sv.call("t", {}, 0.2)["kind"]), (2, "timeout"))

    def test_crash_of_temporary_server_is_remembered(self) -> None:
        lab = Lab(None, [])
        for name, body, fallen in (("fine", self.ANSWER, 0), ("bad", self.ANSWER + "    else: sys.exit('panic')\n", 1)):
            own = lab.child()
            sv = own.start("dump", Path(sys.executable), self.program(body), self.ws / name)
            if fallen:
                sv.call("t", {}, 5)
                sv.proc.wait(5)
            own.close()
            self.assertEqual(len(lab.fallen), fallen)
        self.assertIn("panic", lab.fallen[0])

    def test_command_line(self) -> None:
        self.assertEqual(rules.cli(Path(sys.executable), ["-c", "print(1)"], self.ws / "home").stdout, "1\n")
        self.assertEqual(rules.cli(Path(sys.executable), ["-c", "exit(1)"], self.ws / "home").returncode, 1, "отказ - ещё не падение")
        for until, code, word in ((0, "print(1)", "не запускалась"), (time.monotonic() + 1, "import time; time.sleep(60)", "не завершилась"), (float("inf"), "exit(101)", "упала, код 101")):
            lab = Lab(None, [])
            with self.subTest(word), mock.patch.object(Server, "until", until):
                checks.guard(lab, lambda _: rules.cli(Path(sys.executable), ["-c", code], self.ws / "home"))
            self.assertIn(word, lab.fallen[0])
            self.assertEqual(lab.checks, [])

    def test_waiting_for_a_stuck_index_is_shared(self) -> None:
        """Индекс застрял насовсем: каждая правка ждала бы его заново, и прогон не уложился бы в свой срок."""
        lab, until = mock.Mock(), time.monotonic() + 1
        lab.call.return_value = Answer("dump", "graph status", {}, {"kind": "ok", "text": '"stale": true', "sc": None, "ms": 0}, [])
        with mock.patch.object(index_checks, "WAIT", 0.3):
            for low, high in ((0.9, 5), (0.2, 0.9)):
                begin = time.monotonic()
                self.assertIsNone(index_checks.settle(lab, "graph node", {}, lambda a: False, until)[1])
                self.assertTrue(low <= time.monotonic() - begin < high)

    def test_cancelled(self) -> None:
        with mock.patch.object(Server, "until", 0), mock.patch.object(Server, "cancelled", False):
            with Server(Path(sys.executable), self.program(self.ANSWER), self.ws / "home") as sv:
                Server.cancel()
                sv.proc.wait(5)
                self.assertRaises(Down, Server, Path(sys.executable), self.program(self.ANSWER), self.ws / "next")

    def test_unfinished_report_is_made_again(self) -> None:
        (self.ws / "1.0.0").mkdir()
        (self.ws / "1.0.0/report.json").write_text('{"version": "1.0', encoding="utf-8")
        done = rep("1.0.0", check("a"))
        with mock.patch.object(scan, "scan", return_value=done), mock.patch.object(scan, "save"), mock.patch.object(release, "get", return_value=(None, None)), contextlib.redirect_stdout(io.StringIO()):
            self.assertIs(scan.by_version("1.0.0", mock.Mock(out=self.ws, fresh=False)), done)

    def test_command_printed_all_and_crashed(self) -> None:
        for step, cid, text in ((rules.run, "cli.rules_export", '[{"code": "R"}]'), (rules.commands, "cli.contract", '{"mcp": {}, "x": 1}')):
            for code, want in ((0, "pass"), (101, "fail")):
                lab = Lab(None, [])
                out = mock.Mock(stdout=text.replace("{}", '{"profiles": 1}'), stderr="", returncode=code)
                with self.subTest(cid, code=code), mock.patch.object(rules, "cli", return_value=out), mock.patch.object(rules.stands, "project", side_effect=KeyError if step is rules.run else [self.ws]):
                    try:
                        step(lab, Path("app"), self.ws)
                    except (KeyError, TypeError):  # дальше первой проверки идти незачем
                        pass
                self.assertEqual({c["id"]: c["status"] for c in lab.checks}[cid], want)

    def test_report_without_findings(self) -> None:
        for fmt, full, empty in (("sarif", '{"runs": [{"results": [1]}]}', '{"runs": [{"results": []}]}'), ("json", '{"diagnostics": [1]}', '{"diagnostics": []}'),
                                 ("junit", '<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite><testcase/></testsuite></testsuites>', "<testsuites/>")):
            self.assertEqual([rules.listed(fmt, t) for t in (full, empty, "")], [True, False, False], fmt)

    def test_version_is_checked(self) -> None:
        for out, want in ((dict(stdout="bsl-analyzer version 1.2.3\n", stderr="", returncode=0), "pass"), (dict(stdout="", stderr="panicked", returncode=101), "fail"), (dict(stdout="", stderr="", returncode=0), "fail")):
            with self.subTest(want), mock.patch.object(release.subprocess, "run", return_value=mock.Mock(**out)), mock.patch.object(scan.stands, "build", side_effect=OSError), mock.patch("builtins.print"):
                self.assertEqual({c["id"]: c["status"] for c in scan.scan(Path("app"), None, "1.2.3", False)["checks"]}["cli.version"], want)

    def test_answer_is_kept_whoever_asked_first(self) -> None:
        """Проверки идут одновременно: первым тот же вызов может сделать та, которой сравнение не нужно."""
        lab, sv = Lab(None, []), mock.Mock()
        sv.call.return_value = {"kind": "ok", "text": "{}", "sc": {"rows": [1]}, "ms": 0}
        lab.stands["dump"], lab.locks["dump"] = sv, threading.Lock()
        lab.call("dump", "outline", {})
        self.assertEqual(lab.snap, {})
        lab.call("dump", "outline", {}, keep=True)
        self.assertEqual([a["fields"] for a in lab.snap.values()], [["rows", "rows[]"]])
        self.assertEqual(sv.call.call_count, 1)

    def test_panic_of_living_server_is_noticed(self) -> None:
        lab = Lab(None, [])
        own = lab.child()
        own.start("dump", Path(sys.executable), self.program("print(\"thread 'x' panicked at a.rs:1\", file=sys.stderr, flush=True)\n" + self.ANSWER), self.ws / "h")
        own.close()
        index_checks.protocol(lab)
        self.assertEqual({c["id"]: c["status"] for c in lab.checks}["server.panics"], "fail")

    def test_rules_without_examples(self) -> None:
        """Сменилась разметка описаний: правила остались без проверки, и это должно быть видно."""
        for text, want in (("", "fail"), ("<p>Неправильно:</p><pre><code>А</code></pre>", "pass")):
            lab, sv = Lab(None, []), mock.Mock()
            sv.call.return_value = {"kind": "ok", "text": "", "sc": {"findings": [1], "entries": [{"code": "R"}]}, "ms": 0}
            lab.start = lambda *a: lab.stands.update(rules=sv) or lab.locks.update(rules=threading.Lock()) or sv
            out = mock.Mock(stdout='{"rules": [{"code": "R", "description": "%s"}]}' % text, stderr="")
            with self.subTest(want), mock.patch.object(rules, "cli", return_value=out), mock.patch.object(rules, "ready"), mock.patch.object(rules.stands, "project"), mock.patch.object(rules.stands, "workspace"):
                rules.run(lab, Path("app"), self.ws)
            self.assertEqual({c["id"]: c["status"] for c in lab.checks}["rules.examples"], want)

    def test_editor_mode_died_or_hung(self) -> None:
        """Каждый следующий запрос ждал бы ответа заново: прогон не кончился бы за час."""
        for body, until, word in (("sys.exit('panic')", float("inf"), "panic"), ("time.sleep(60)", 0, "нет ответа"),
                                  ("sys.stdout.write('Content-Length: 3\\n\\n{no'); sys.stdout.flush(); time.sleep(60)", float("inf"), "не разобрать")):
            lab, popen, begin = Lab(None, []), subprocess.Popen, time.monotonic()
            with self.subTest(word), mock.patch.object(Server, "until", until), mock.patch.object(lsp.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program(body)], **kw)):
                lsp.run(lab, Path("app"), self.ws / word.split()[0])
            self.assertIn(word, lab.fallen[0])
            self.assertLess(time.monotonic() - begin, 30)

    def test_editor_answers_but_the_run_is_too_long(self) -> None:
        body = ("while True:\n    n = 0\n    while (s := sys.stdin.buffer.readline().strip()): n = int(s.split()[-1])\n    m = json.loads(sys.stdin.buffer.read(n)) if n else sys.exit()\n"
                "    if 'id' in m:\n        time.sleep(0.2); d = json.dumps({'id': m['id'], 'result': {}}).encode(); sys.stdout.buffer.write(b'Content-Length: %d\\r\\n\\r\\n' % len(d) + d); sys.stdout.buffer.flush()\n")
        lab, popen, begin = Lab(None, []), subprocess.Popen, time.monotonic()
        with mock.patch.object(Server, "until", begin + 2), mock.patch.object(lsp.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program(body)], **kw)):
            lsp.run(lab, Path("app"), self.ws / "ws")
        self.assertIn("нет ответа", lab.fallen[0])
        self.assertLess(time.monotonic() - begin, 10)

    def test_http_waits_no_longer_than_the_run(self) -> None:
        lab, popen, begin = Lab(None, []), subprocess.Popen, time.monotonic()
        body = "import socket\ns = socket.socket(); s.bind(('127.0.0.1', int(sys.argv[1]))); s.listen(50); time.sleep(60)\n"
        with mock.patch.object(Server, "until", begin + 2), mock.patch.object(http_checks.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program(body), a[a.index("--port") + 1]], **kw)):
            http_checks.run(lab, Path("app"), self.ws / "ws")
        self.assertIn("нет ответа", lab.fallen[0])
        self.assertLess(time.monotonic() - begin, 15)

    def test_http_answer_is_cut(self) -> None:
        """Сервер упал посреди ответа: это падение, а не сбой самой проверки."""
        body = ("import socket\ns = socket.socket(); s.bind(('127.0.0.1', int(sys.argv[1]))); s.listen(5); c = s.accept()[0]; c.recv(65536)\n"
                "c.sendall(b'HTTP/1.1 200 OK\\r\\nTransfer-Encoding: chunked\\r\\n\\r\\n5\\r\\nab'); c.close(); sys.exit('panic')\n")
        lab, popen = Lab(None, []), subprocess.Popen
        with mock.patch.object(http_checks.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program(body), a[a.index("--port") + 1]], **kw)):
            http_checks.run(lab, Path("app"), self.ws / "ws")
        self.assertIn("panic", lab.fallen[0])

    def test_http_connection_is_cut_by_a_live_server(self) -> None:
        """Отказ чужому Host приходит раньше, чем прочитан запрос: соединение может оборваться, а сервер жив."""
        popen = subprocess.Popen
        for exc in (http.client.RemoteDisconnected("Remote end closed connection without response"), urllib.error.URLError(BrokenPipeError(32, "Broken pipe")), ConnectionAbortedError(103, "aborted")):
            for always in (False, True) if isinstance(exc, ConnectionAbortedError) else (False,):
                lab, left = Lab(None, []), [exc] * (99 if always else 1)

                def answer(req, **_):
                    if req.get_header("Host") and left:
                        raise left.pop()
                    raise urllib.error.HTTPError(req.full_url, 403, "", {}, io.BytesIO(b"no"))
                with self.subTest(exc=exc, always=always), mock.patch.object(http_checks.OPENER, "open", answer), mock.patch.object(
                        http_checks.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program("time.sleep(60)")], **kw)):
                    http_checks.run(lab, Path("app"), self.ws / "ws")
                self.assertEqual(lab.fallen, [])
                self.assertEqual({c["id"]: c["status"] for c in lab.checks}["http.host"], "fail" if always else "pass")

    def test_fake_base_log_is_not_mixed(self) -> None:
        """Стенды live и faults работают одновременно, а журнал поддельной базы у них общий."""
        lab = Lab(mock.Mock(log=[]), [])
        for name in ("live", "faults"):
            lab.start(name, Path(sys.executable), self.program(self.ANSWER), self.ws)
        self.assertIs(lab.locks["live"], lab.locks["faults"])
        for sv in lab.stands.values():
            sv.close()

    def test_wrong_key_is_not_a_crash(self) -> None:
        r = subprocess.run([sys.executable, scan.__file__, "--binary", str(self.ws / "нет")], capture_output=True, timeout=60)
        self.assertEqual(r.returncode, 4)

    def test_own_settings_are_dropped(self) -> None:
        with mock.patch.dict("os.environ", {"BSL_PLATFORM_PATH": "/opt/1cv8", "NAPARNIK_TOKEN": "x", "https_proxy": "http://localhost"}):
            env = clean_env(self.ws / "home")
        self.assertNotIn("NAPARNIK_TOKEN", env)
        self.assertNotIn("https_proxy", env)
        self.assertTrue(env["BSL_PLATFORM_PATH"].startswith(str(self.ws)))


class Network(unittest.TestCase):
    def test_failure_is_unavailable(self) -> None:
        for exc in (OSError("нет сети"), http.client.IncompleteRead(b"")):
            with self.subTest(exc), mock.patch("urllib.request.urlopen", side_effect=exc), mock.patch("time.sleep"):
                self.assertRaises(release.Unavailable, release.fetch, "https://example.invalid/")

    def test_baseline(self) -> None:
        with mock.patch.object(release, "versions", return_value=["0.4.9", "0.4.10", "0.4.11"]), mock.patch.object(release, "checksums", side_effect=lambda v: {} if v == "0.4.11" else {"x": "0"}), mock.patch("builtins.print"):
            self.assertEqual(release.published("0.4.10", same=True), "0.4.10", "сборка из develop против выпуска того же номера")
            self.assertEqual(release.published("0.4.11", same=True), "0.4.10", "файлов к новой метке ещё нет")
            self.assertEqual(release.published("0.4.10"), "0.4.9")
            for publish, want in ((False, "0.4.10"), (True, "0.4.9")):
                args = argparse.Namespace(baseline=None, binary=Path("x"), publish=publish)
                with self.subTest(publish=publish), mock.patch.object(scan, "by_version", side_effect=lambda v, _: v):
                    self.assertEqual(scan.previous(args, "0.4.10"), want, "повтор задачи после публикации не сравнивает выпуск с самим собой")



class PreviousRelease(unittest.TestCase):
    def test_failed_start_is_repeated(self) -> None:
        """Прошлая версия один раз не запустилась: без повтора сравнивать было бы не с чем."""
        cut, full = rep("1.0.0", check("server.start", "fail")), rep("1.0.0", check("a"))
        for runs, seconds, want in (([cut, full], 1, full), ([full], 1, full), ([cut], scan.LIMIT, cut)):
            with self.subTest(len(runs)), tempfile.TemporaryDirectory() as tmp, mock.patch.object(scan, "scan", side_effect=runs), \
                    mock.patch.object(scan, "save"), mock.patch.object(release, "get", return_value=(None, None)), \
                    mock.patch("time.monotonic", side_effect=[0, seconds]):
                self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), want)

    def test_half_written_report_is_replaced(self) -> None:
        full = rep("1.0.0", check("a"))
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(scan, "scan", return_value=full), mock.patch.object(scan, "save"), mock.patch.object(release, "get", return_value=(None, None)), mock.patch("builtins.print"):
            (Path(tmp) / "1.0.0").mkdir()
            for text in ('{"checks": [', "{}"):
                (Path(tmp) / "1.0.0/report.json").write_text(text, encoding="utf-8")
                self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), full)

    def test_checksums_are_not_text(self) -> None:
        with mock.patch.object(release, "fetch", return_value=b"\xff\xfe"):
            self.assertEqual(release.checksums("1.0.0"), {})

    def test_wrong_checksum_is_unavailable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(release, "checksums", return_value={release.asset(): "0"}), mock.patch.object(release, "fetch", return_value=b"x"), mock.patch("builtins.print"):
            self.assertRaisesRegex(release.Unavailable, "SHA-256", release.get, "1.0.0", Path(tmp))


if __name__ == "__main__":
    unittest.main()
