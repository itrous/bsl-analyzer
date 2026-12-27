"""Что останавливает выпуск, а что нет. Без сервера и сети: python -m unittest discover tests/release_scan"""

from __future__ import annotations

import argparse
import contextlib
import copy
import hashlib
import http.client
import io
import json
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
from collections import Counter
from pathlib import Path
from typing import Any
from unittest import mock

import scan
from bslmap import checks, contract, debugger, fake1c, http_checks, index_checks, lsp, model as m, release, report, rows, rules, units
from bslmap.bsltext import methods
from bslmap.effects import BASE, EFFECTS, PRICE, cut
from bslmap.lab import Answer, Lab, fields, panicked
from bslmap.server import Down, Server, clean_env


def check(cid: str, status: str = "pass", **kw) -> dict:
    return {"id": cid, "title": cid, "status": status, "tool": None, "param": None, "area": "answer", "sev": "major", "cause": cid, "actual": "", **kw}


def rep(version: str, *checks: dict) -> dict:
    schema = {"t": {"description": "", "required": ["q"], "params": {p: {"type": "string", "description": "", "enum": []} for p in ("q", "tz")}}}
    answer = {"tool": "t", "args": {}, "answer": "{}", "fields": ["rows", "rows[].line", "rows[].path"]}
    return {"format": report.FORMAT, "version": version, "calls": 1, "seconds": 1, "checks": [check("server.alive"), *checks], "schema": schema, "answers": {"t {}": answer}}


DEBUG = ("action", "auto_attach", "condition", "config_root", "direction", "expression", "extensions", "host", "infobase", "line", "max_output_tokens", "module", "port", "stack_level", "target", "timeout_secs")
CRASH = dict(status="fail", cause="scanner-crash", actual="AttributeError")


def outcome(old: dict | Exception | None, *runs: dict, keys: tuple[str, ...] = ()) -> tuple[int, dict, str]:
    """Весь путь scan.main без сервера: код, отчёт и напечатанное. Лишний или недостающий прогон - ошибка."""
    out, kept = io.TextIOWrapper(io.BytesIO(), encoding="utf-8"), []
    with mock.patch.object(sys, "argv", ["scan.py", "--release", "1.1.0", *keys]), mock.patch.object(scan.signal, "signal"), mock.patch.object(release, "get", return_value=(None, None)), \
            mock.patch.object(scan, "scan", side_effect=[copy.deepcopy(r) for r in runs]) as scans, mock.patch.object(scan, "previous", side_effect=[copy.deepcopy(old)]), \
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

    def test_map_can_be_switched_off(self) -> None:
        """Без карты код возврата, отчёт и сводка те же, а карта прошлого прогона не остаётся."""
        self.new["checks"][1] = check("a", "fail")
        usual, short = outcome(self.old, self.new, self.new), outcome(self.old, self.new, self.new, keys=("--no-map",))
        self.assertEqual((usual[2].count("\nКарта: "), short[2].count("Карта: ")), (1, 0))
        self.assertEqual((*usual[:2], [x for x in usual[2].splitlines() if x and not x.startswith("Карта: ")]), (*short[:2], [x for x in short[2].splitlines() if x]))
        for page in (True, False):
            with self.subTest(page), tempfile.TemporaryDirectory() as tmp, mock.patch.object(report, "html", side_effect=lambda r, d, path: path.write_text("новая", encoding="utf-8")):
                Path(tmp, "map.html").write_text("прошлая", encoding="utf-8")
                scan.save(self.old, None, Path(tmp), page)
                self.assertEqual([p.read_text(encoding="utf-8") for p in Path(tmp).glob("map.html")], ["новая"] if page else [])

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
        was["enum"] = []
        self.assertEqual(self.why(), {"schema.t.tz": "принимает только значения из списка"}, "раньше годилось любое")
        for status, want in (("fail", {"schema.t.tz"}), ("pass", set())):
            for r in (self.old, self.new):
                r["checks"] = [c for c in r["checks"] if c["id"] != "t.tz.bad_value"] + [check("t.tz.bad_value", status, tool="t", param="tz")]
            self.assertEqual(set(self.why()), want, "чужое значение отклонялось и без списка" if not want else "")
        for own, others, want in ((None, ("pass", "pass"), False), (None, ("pass", "fail"), True), ("fail", ("pass", "pass"), True), ("pass", ("fail", "pass"), False)):
            for r in (self.old, self.new):
                r["checks"] = [c for c in r["checks"] if not c["id"].endswith("tz.bad_value")] + [check(f"{u}.tz.bad_value", s, tool="t", param="tz") for u, s in zip(("t", "t a", "t b", "tt"), (own, *others, "pass")) if s]
            self.assertEqual("schema.t.tz" in self.why(), want, f"у действия {own}, у соседних {others}")
        now["enum"] = ["a", "c"]
        for unit, given, fields_, want in (("t", "a", [], None), ("t", "b", [], "b"), ("t", ["a", "b"], [], "b"), ("t", "b", None, None), ("t a", "b", [], None), ("t", None, [], None)):
            self.old["answers"]["t {}"].update(tool=unit, args={"tz": given}, fields=fields_)
            self.assertEqual(self.why().get("schema.t.tz"), want and f"больше не принимает: {want}", "в новом списке должно быть всё, с чем вызов удавался")
        self.old["answers"]["t {}"].update(tool="t", args={"tz": 3}, fields=[])
        now["enum"] = [1, 2]
        self.assertEqual(self.why().get("schema.t.tz"), "больше не принимает: 3", "нестроковые значения тоже учитываются")
        self.old["answers"]["t {}"].update(tool="t", args={"tz": True}, fields=[])
        self.assertEqual(self.why().get("schema.t.tz"), "больше не принимает: True", "True не равен 1")
        self.old["schema"]["t"]["params"]["tz"].update(type="любой", enum=[True])
        self.new["schema"]["t"]["params"]["tz"].update(type="любой", enum=[1])
        self.assertEqual(self.why().get("schema.t.tz"), "больше не принимает: True", "замена [True] на [1] в enum видна")
        self.old["schema"]["t"]["params"]["tz"].update(type="string", enum=[])
        self.new["schema"]["t"]["params"]["tz"].update(type="string", enum=["a", "c"])
        self.assertEqual(report.accepted({"answers": {"": {"tool": "t", "args": {"codes": ["нет_такой"]}, "fields": []}}}, "t", "codes"), [], "о чужом значении ответ и говорит")
        self.assertEqual(report.accepted({"answers": {"": {"tool": "event_log", "args": {"level": checks.NO_LEVEL}, "fields": []}}}, "event_log", "level"), [], "такого уровня нет, и новый список вправе его отклонить")
        for cid, unit, param, want in (("tt.tz.bad_value", "t", "tz", False), ("debug.unknown_action", "debug", "action", True), ("debug.unknown_action", "debug", "tz", False)):
            self.assertEqual(report.picky({cid: check(cid)}, unit, param), want, cid)
            self.assertFalse(report.picky({cid: check(cid, "fail")}, unit, param), cid)

    def test_enum_behind_a_reference(self) -> None:
        """Перечисление Rust в схеме - ссылка, а у значений с описаниями ещё и oneOf из const. Для сравнения это строка со списком."""
        listed = {"type": "string", "enum": ["in", "out"]}
        named = {"oneOf": [{"type": "string", "const": "in", "description": "входящие"}, {"type": "string", "const": "out"}]}
        spec = lambda d, defs: units.params_of({"name": "t", "inputSchema": {"properties": {"dir": d}, "$defs": defs}})["t"]["params"]["dir"]  # noqa: E731
        for body in (listed, named):
            for d in ({"$ref": "#/$defs/Dir"}, {"anyOf": [{"$ref": "#/$defs/Dir"}, {"type": "null"}], "description": "куда"}, {"type": ["array", "null"], "items": {"$ref": "#/$defs/Dir"}}):
                with self.subTest(d=d, body=body):
                    got = spec(d, {"Dir": body})
                    self.assertEqual((report.enum(got), report.kind(got)), (["in", "out"], "array<string>" if "items" in d else "string"))
        self.assertEqual(report.enum(spec({"$ref": "#/$defs/A"}, {"A": {"$ref": "#/$defs/Dir"}, "Dir": listed})), ["in", "out"], "ссылка на ссылку")
        self.assertEqual(report.enum(spec({"type": ["string", "null"], "enum": ["in", "out", None]}, {})), ["in", "out"])
        self.assertEqual(report.kind(spec({"anyOf": [{"type": "integer"}, {"type": "string"}, {"type": "null"}]}, {})), "integer", "несколько типов: как раньше, первый")
        self.assertEqual(report.kind(spec({"$ref": "#/$defs/Loop"}, {"Loop": {"type": "array", "items": {"$ref": "#/$defs/Loop"}}}))[:12], "array<array<", "ссылка на себя не зацикливает")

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

    def test_changed_text_is_shown(self) -> None:
        """Карта показывает, как изменился текст ответа. У вызова, который текста не хранит, сравниваются только поля."""
        for was, now, shown in (({"answer": "а"}, {"answer": "б"}, 1), ({"answer": "а"}, {"answer": "а"}, 0), ({}, {"answer": "а"}, 0), ({"answer": "а"}, {}, 0)):
            for r, text in ((self.old, was), (self.new, now)):
                r["answers"]["t {}"] = {"tool": "t", "args": {}, "stand": "dump", "fields": ["rows"], **text}
            self.assertEqual(len(report.compare(self.old, self.new)["answers"]), shown)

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

    def test_previous_version_broke_once(self) -> None:
        """Сбой самой проверки у прошлой версии не повторился. У новой такой строки нет, и это не потеря, а потеря рядом - потеря."""
        for order in (1, -1):
            old, again = [rep("1.0.0", check("a"), check("b"), check("scanner.crash.f.g.1", **CRASH)), rep("1.0.0", check("a"), check("b"))][::order]
            report.confirm(old, again, None)
            self.assertEqual(outcome(old, rep("1.1.0", check("a"), check("b")))[0], 0)
            code, kept, _ = outcome(old, *[rep("1.1.0", check("a"))] * 2)
            self.assertEqual((code, list(kept["verdict"]["stops"])), (1, ["b"]))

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

    def test_without_previous_release(self) -> None:
        """Сравнивать не с чем: прошлый выпуск не скачался или сравнение выключено. Отчёт всё равно нужен."""
        lost = release.Unavailable("прошлый выпуск не скачался")
        for title, bad in (*((cid, self.blind(cid)) for cid in self.IDS), ("проверка сломалась на ответе", check("scanner.crash.calls.calls.9", **CRASH))):
            good = {**bad, "status": "pass"} if bad["cause"] == "scanner" else check("b")
            for old, keys, calm in ((lost, (), 3), (None, ("--baseline", "no"), 0)):
                for second, want in ((bad, 3), (good, calm)):
                    with self.subTest(title, keys=keys, second=second["status"]):
                        code, kept, text = outcome(old, rep("1.1.0", check("a"), bad), rep("1.1.0", check("a"), second), keys=keys)
                        self.assertEqual((code, "Нестабильно" in text, "Сравнить не с чем" in text), (want, second is good, old is lost), text)
                        self.assertEqual(kept["unstable"], {})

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


class ExtraRows(unittest.TestCase):
    """Нужное в ответе есть, а рядом лишняя, повторная, чужая или пустая строка: проверка списка обязана её заметить."""

    RULES = {"SelfAssign", "ParseError"}
    TYPES = {m.STR: "Строка(50)", m.NUM: "Число(15, 2)", "xs:boolean": "Булево", "xs:dateTime": "ДатаВремя"}

    def table(self, title: str, rows: list) -> str:
        name = lambda t: self.TYPES.get(t) or ("{}.{}".format(m.KINDS[t[4:].split("Ref.")[0]].ru, t.split(".")[1]) if "Ref." in t else t)  # noqa: E731
        return f"## {title} ({len(rows)})\n\n| Имя | Тип |\n|-----|-----|\n" + "".join(f"| {n} | {'; '.join(map(name, [t] if isinstance(t, str) else t))} |\n" for n, _, t in rows) + "\n" if rows else ""

    def answer(self, unit: str, args: dict) -> str:
        """Верный ответ из модели в той записи, в какой его присылает программа."""
        if unit == "metadata tree":
            k = next((k for k in m.KINDS.values() if k.ru == args.get("filter")), None)
            if not k:
                return "нет такого"
            names = checks.model_names(k.en)
            if k.en == "Subsystem":  # вложенные названы полным путём
                names = [p[11:-4].replace("/Subsystems/", ".Subsystem.") for p in m.dump_files() if p.startswith("Subsystems/") and p.endswith(".xml")]
            return f"# {k.many} ({len(names)})\n" + "".join(f"- {n}\n" for n in names)
        o = next((o for o in m.OBJECTS if unit == "metadata object" and m.KINDS[o.kind].ru == args["object_type"] and o.name == args["object_name"]), None)
        if not o:
            return "нет такого"
        t = rows.worlds()["dump"].thing(o.kind, o.name)

        def full(head: str, own: list) -> list:
            """Свои строки раздела и те, что объект получает от платформы."""
            types = {**rows.STANDARD_TYPES, **t.lengths, "Ссылка": o.ru, "Родитель": o.ru, **t.parts.get(head, {}), **t.tabs.get(head, {})}
            return [*own, *((n, "", types.get(n) or "Строка") for h, n in sorted(t.must) if h == head and n not in [x[0] for x in own])]
        tabs = {**dict(o.tabs), **{h: [] for h, _ in t.must if h in t.tabs and h not in dict(o.tabs)}}
        text = f"# {o.ru}\n\n" + self.table("Реквизиты", full("Реквизиты", o.attrs)) + self.table("Измерения", o.dims) + self.table("Ресурсы", o.res) + (f"## Табличные части ({len(tabs)})\n\n" if tabs else "")
        text += "".join("#" + re.sub(r" \(\d+\)", "", self.table(h, full(h, own)), count=1) for h, own in tabs.items())
        return text + (f"## Значения перечисления ({len(o.values)})\n\n" + "".join(f"- {n}\n" for n, _ in o.values) if o.values else "")

    def statuses(self, step: Any, mask: str, damage: Any = lambda text: text) -> dict[str, str]:
        target = "metadata tree" if step is checks.kinds else "metadata object"
        lab = Lab(None, [])
        lab.schema = {u: {"description": "", "params": {}, "required": []} for u in BASE}

        def call(stand: str, unit: str, args: Any = None, **_: Any) -> Answer:
            text = self.answer(unit, args or {})
            return Answer(stand, unit, args, {"kind": "ok", "text": damage(text) if unit == target and text.startswith("#") else text, "sc": None, "ms": 1}, [])
        lab.call = call  # type: ignore[method-assign]
        step(lab)
        return {c["id"]: c["status"] for c in lab.checks if re.fullmatch(mask, c["id"])}

    def test_tree(self) -> None:
        more = lambda text, row: re.sub(r"\((\d+)\)", lambda x: f"({int(x[1]) + 1})", text, count=1) + row  # noqa: E731
        first = lambda text: re.search(r"(?m)^- .*\n", text)[0]  # noqa: E731
        good = self.statuses(checks.kinds, r"kind\..*\.дерево")
        self.assertEqual(set(good.values()), {"pass"})
        for what, damage in {"лишняя": lambda t: more(t, "- Чужой\n"), "повтор": lambda t: more(t, first(t)), "чужая приставка": lambda t: t.replace("- ", "- Чужой.", 1), "число в заголовке": lambda t: more(t, ""),
                             "число в заголовке меньше": lambda t: re.sub(r"\(\d+\)", "(0)", t, count=1), "не узнана": lambda t: t + "и ещё что-то\n", "пустое имя": lambda t: more(t, "- \n"), "нет строки": lambda t: t.replace(first(t), "", 1)}.items():
            with self.subTest(what):
                self.assertEqual(self.statuses(checks.kinds, r"kind\..*\.дерево", damage), dict.fromkeys(good, "fail"))
        for kind, was, now in (("Document", "- ЗаказПокупателя", "- Чужой.ЗаказПокупателя"), ("Subsystem", "- Продажи.Subsystem.Розница\n", "- Склад.Розница\n"), ("Catalog", "- Склады", "- Документ.Склады")):
            with self.subTest(now):
                got = self.statuses(checks.kinds, r"kind\..*\.дерево", lambda t: t.replace(was, now))
                self.assertEqual([i for i, s in got.items() if s == "fail"], [f"kind.{kind}.дерево"])

    def test_card(self) -> None:
        mask = r"card\.[A-Z]\w+\.\w+"
        good = self.statuses(checks.objects, mask)
        self.assertEqual(set(good.values()), {"pass"})
        table = [i for i in good if not i.startswith("card.Enum.")]
        row = re.compile(r"(?m)(?<=-----\|\n)\| (\w+) \| (.*) \|\n")
        for what, damage in {"лишняя": lambda t: row.sub(r"\g<0>| Чужой | \2 |\n", t, count=1), "второй тип": lambda t: row.sub(r"\g<0>| \1 | ВидСчета |\n", t, count=1), "повтор": lambda t: row.sub(r"\g<0>\g<0>", t, count=1), "чужой тип": lambda t: row.sub(r"| \1 | Чужой.\2 |\n", t, count=1),
                             "чужая приставка": lambda t: row.sub(r"| Чужой.\1 | \2 |\n", t, count=1), "пустой тип": lambda t: row.sub(r"| \1 |  |\n", t, count=1), "нет строки": lambda t: row.sub("", t, count=1)}.items():
            with self.subTest(what):
                got = self.statuses(checks.objects, mask, damage)
                self.assertEqual([i for i in table if got[i] != "fail"], [])
        for what, damage in {"число в заголовке": lambda t: re.sub(r"\((\d+)\)", lambda x: f"({int(x[1]) + 1})", t, count=1), "лишний раздел": lambda t: t + "\n## Операции (1)\n\n| Имя | Тип |\n|---|---|\n| А | Булево |\n"}.items():
            with self.subTest(what):
                self.assertEqual(self.statuses(checks.objects, mask, damage), dict.fromkeys(good, "fail"))
        self.assertEqual(self.statuses(checks.objects, mask, lambda t: t + "\n## Незнакомый раздел (1)\n\n| Имя | Тип |\n|---|---|\n| А | Булево |\n"), good)
        got = self.statuses(checks.objects, mask, lambda t: t + "- Чужой\n" if "Значения" in t else t)
        self.assertEqual([i for i, s in got.items() if s == "fail"], [i for i in good if i.startswith("card.Enum.")])
        for name in ("Ссылка", "ПометкаУдаления", "Наименование"):  # их нет в XML объекта, их даёт платформа
            lost = lambda t: re.sub(rf"(?s)## Реквизиты \((\d+)\)(.*?)\| {name} \|[^\n]*\n", lambda x: f"## Реквизиты ({int(x[1]) - 1}){x[2]}", t, count=1)  # noqa: B023, E731
            with self.subTest(name):
                self.assertEqual(self.statuses(checks.objects, r"card\.Catalog\.\w+", lost), dict.fromkeys([i for i in good if i.startswith("card.Catalog.")], "fail"))

    def test_filter_of_links(self) -> None:
        """Отбор связей по виду: в ответе только названный вид."""
        case = next(e for e in EFFECTS if (e.tool, e.param) == ("graph callees", "edge_kinds"))
        ask = lambda *kinds: Answer("dump", case.tool, {}, {"kind": "ok", "text": "", "ms": 1, "sc": {"result": {"nodes": [{"id": "mdo/Catalog/Номенклатура"}, *({"id": k} for k in kinds[1:])], "edges": [{"kind": k} for k in kinds]}}}, [])  # noqa: E731
        everything = ask("query_ref", "call", "manager_access")
        self.assertTrue(case.test(ask("query_ref"), everything))
        self.assertFalse(case.test(ask("query_ref", "call"), everything))
        self.assertFalse(case.test(everything, everything))

    def samples(self) -> list[tuple[str, dict, Any, list]]:
        """(инструмент, аргументы, верный ответ, запросы к базе). Ответы записаны вручную: по ним видно, верен ли сам эталон."""
        prices, calls = "CommonModules/Цены/Ext/Module.bsl", "CommonModules/Запуск/Ext/Module.bsl"
        span = lambda *at: dict(zip(("start_line", "start_character", "end_line", "end_character"), at))  # noqa: E731
        spot = lambda path, at, box: {"root_id": "", "path": path, "range": span(*at), "enclosing_range": span(*box)}  # noqa: E731
        direct, twice, case, run = (0, 0, 2, 14), (4, 0, 7, 14), (19, 0, 21, 14), (10, 0, 12, 12)
        site = lambda line, box, a=6, b=17: spot(calls, (line, a, line, b), box)  # noqa: E731
        call = lambda line, box, end=19: site(line, box, 1, end)  # noqa: E731 - в графе место вызова со скобками, в references - одно имя
        edge = lambda name, *sites: {"from": f"method/common/Запуск/{name}", "kind": "call", "provenance": "resolved", "call_sites_total": len(sites), "call_sites": list(sites)}  # noqa: E731
        node = lambda name, box: {"id": f"method/common/Запуск/{name}", "kind": "method", "name": name, "module": "ОбщийМодуль.Запуск", "is_export": True, "signature": f"Процедура {name}() Экспорт",  # noqa: E731
                                  "location": spot(calls, (box[0], 10, box[0], 10 + len(name)), box)}
        attr = lambda name, shown: {"member_kind": "attribute", "kind": "Реквизит", "name": name, "type": shown, "origin": "metadata", "type_variants": [{"presentation": shown}]}  # noqa: E731
        part = lambda kind, name, line, box, end, *params: {"name": name, "kind": kind, "export": True, "directives": [], "params": list(params), "range": span(line, 8 + 2 * (kind == "procedure"), line, end), "enclosing_range": span(*box)}  # noqa: E731
        log = {"mode": "ok", "path": "/query", "body": {"query": "ВЫБРАТЬ 1", "limit": 100}}
        base = fake1c.reply("/query", log["body"])[1]
        return [
            ("graph callers", {"id": PRICE}, {"result": {"nodes": [node("Прямо", direct), node("ДваРаза", twice), node("ДругимРегистром", case)], "edges": [edge("Прямо", call(1, direct)), edge("ДваРаза", call(5, twice), call(6, twice, 32)), edge("ДругимРегистром", call(20, case))],
                                                         "returned": 3, "total": 3, "in_total": 3, "by_kind": {"call": 3}, "by_provenance": {"resolved": 3}}}, []),
            ("references", {"symbol": "Цены.Пересчитать"}, {"symbol": "Цены.Пересчитать", "anchor": {"graph_id": "method/common/Цены/Пересчитать"}, "references": [
                {"kind": "declaration", "location": spot(prices, (10, 8, 10, 19), run)}, *({"kind": "call", "location": site(line, box)} for line, box in ((1, direct), (5, twice), (6, twice), (20, case)))],
                "files": [{"location": {"root_id": "", "path": prices}, "count": 1}, {"location": {"root_id": "", "path": calls}, "count": 4}], "total": 5}, []),
            ("graph resolve", {"query": "Пересчитать"}, {"result": {"query": "Пересчитать", "candidates": [{"id": "method/common/Цены/Пересчитать", "display": "Пересчитать", "match": "exact", "category": "module_method", "provider": "module_members",
                                                                                                         "address": {"graph_id": "method/common/Цены/Пересчитать", "symbol": "Цены.Пересчитать", "location": spot(prices, (10, 8, 10, 19), run)}}],
                                                                    "providers": [{"provider": "module_members", "state": "ready"}], "total": 1}}, []),
            ("search search_code", {"query": "Курс"}, {"hits": [{"rank": n, "symbol": name, "kind": "function", "graph_id": f"method/common/Цены/{name}", "root_id": "", "path": prices, "line_start": line + 1, "line_end": line + 3,
                                                                 "location": {"root_id": "", "path": prices, "enclosing_range": span(line, 0, line + 3, 0)}, "snippet": "\n".join(m.M_PRICES.split("\n")[line:line + 3])} for n, (name, line) in enumerate((("Курс", 15), ("Пересчитать", 10)), 1)],
                                                       "total": 2, "shown": 2}, []),
            ("symbol_info", {"symbol": "Документ.Оплата"}, {"symbol": "Документ.Оплата", "kind": "metadata object", "container": {"kind": "Документ", "name": "Оплата"}, "signature": "Документ.Оплата — 6 реквизит(ов), 0 табличн. част(и)",
                                                            "members": [attr("Дата", "ДатаВремя"), attr("Номер", "Строка(9)"), attr("ПометкаУдаления", "Булево"), attr("Проведен", "Булево"), attr("Ссылка", "Документ.Оплата"), attr("Сумма", "Число(15, 2)")]}, []),
            ("metadata object", {"object_type": "Документ", "object_name": "Оплата"}, {"object": {"name": "Оплата", "mdo_type": "Document", "object_belonging": "Own", "uuid": "9d0bf672-cea8-2d1a-6335-eb5588efa765", "tabular_sections": [], "attributes": [
                {"name": "Ссылка", "attr_type": {"Ref": {"mdo_type": "Document", "name": "Оплата"}}}, {"name": "ПометкаУдаления", "attr_type": "Boolean"}, {"name": "Номер", "attr_type": {"String": {"length": 9}}}, {"name": "Дата", "attr_type": "DateTime"},
                {"name": "Проведен", "attr_type": "Boolean"}, {"name": "Сумма", "attr_type": {"Number": {"precision": 15, "scale": 2}}}], "read_properties": {"synonym": {"ru": "Оплата"}, "members": [{"path": ["Attribute", "Сумма"], "synonym": {"ru": "Сумма"}}]}}}, []),
            ("outline", {"path": prices}, {"location": {"root_id": "", "path": prices}, "members": [], "regions": [{"name": "ПрограммныйИнтерфейс", "kind": "region", "range": span(0, 9, 0, 29), "enclosing_range": span(0, 0, 22, 13), "regions": [], "members": [
                part("function", "Пересчитать", 10, run, 19, {"name": "ДатаПересчета", "by_value": False, "default": {"state": "value", "text": "Неопределено"}}),
                part("function", "Курс", 15, (15, 0, 17, 12), 12, {"name": "Валюта", "by_value": True, "default": {"state": "required"}}), part("procedure", "НикемНеВызывается", 19, (19, 0, 20, 14), 27)]}]}, []),
            ("diagnostics catalog", {}, {"entries": [{"code": "SelfAssign"}, {"code": "ParseError"}], "count": 2}, []),
            ("diagnostics snippet", {"code": "А = А;"}, {"result": {"findings": [{"code": "SelfAssign", "message": "м", "severity": "error", "range": {"start_line": 0, "start_column": 0, "end_line": 0, "end_column": 6}}], "counts": {"error": 1}}}, []),
            ("event_log", {}, {"columns": base["columns"], "rows": base["rows"], "returned": len(base["rows"]), "total": base["total"]}, [log]),
        ]

    def wrong(self, unit: str, args: dict, data: Any, seen: Any = (), stand: str = "dump", text: str = "") -> list[str]:
        a = Answer("live" if seen else stand, unit, args, {"kind": "ok", "text": text or json.dumps(data, ensure_ascii=False), "sc": data, "ms": 1}, list(seen))
        return rows.wrong(a, rows.worlds()[stand], self.RULES)

    def test_method_of_an_extension(self):
        """Метод расширения назван без расширения (0.4.10) и с ним: верны оба имени. Чужое расширение, чужой модуль, метод самой конфигурации под именем расширения и два имени в одном ответе - сбой."""
        asked, base, own, new = "method/common/Цены/Курс", "method/common/Цены/Пересчитать", "method/common/др_Цены/др_Скидка", "method/ext/Доработки/common/др_Цены/др_Скидка"

        def bad(*ends: str, nodes: tuple = ()) -> bool:
            edges = [{"from": n, "kind": "call", "provenance": "resolved"} for n in ends]
            shown = [{"id": n, "kind": "method", "name": n.split("/")[-1]} for n in nodes or ends]
            said = self.wrong("graph callers", {"id": asked}, {"result": {"root": {"id": asked}, "nodes": shown, "edges": edges, "returned": len(shown), "total": len(shown)}}, stand="ext")
            return any(re.search("в проекте нет|нет связи|и без него", s) for s in said)

        self.assertEqual([bad(base, own), bad(base, new)], [False, False])
        self.assertEqual([bad(base), bad(base, new.replace("Доработки", "Чужое")), bad("method/ext/Доработки/common/Цены/Пересчитать", new), bad(base, own, nodes=(base, new))], [True] * 4)
        found = lambda node: self.wrong("symbol_info", {"symbol": "др_Цены.др_Скидка"}, {"symbol": "др_Цены.др_Скидка", "graph_id": node}, stand="ext")  # noqa: E731
        alien = ("method/ext/Доработки/common/Цены/Курс", "method/ext/Доработки/common/Цены/др_Скидка", "method/ext/Цены/common/др_Цены/др_Скидка")
        self.assertEqual([any(i in s for s in found(i)) for i in (own, new, *alien)], [False, False, True, True, True])

    def damaged(self, x: Any, at: str = "") -> Any:
        """(где, что испорчено, испорченная копия) для каждого поля и каждого списка ответа."""
        def alien(r: list) -> list:
            new = copy.deepcopy(r[0])
            key = next((k for k in ("name", "display", "symbol", "code", "path", "from", "provider", "presentation", "procedure") if isinstance(new, dict) and isinstance(new.get(k), str)), None)
            if key:
                new[key] = "Чужой" + new[key]
            elif isinstance(new, dict):
                new.update({"location": {**new["location"], "path": "Чужой"}} if "location" in new else {"path": ["Чужой"]})
            return [*r, new if isinstance(new, dict) else ["Чужой", *new[1:]] if isinstance(new, list) else "Чужой"]
        for k, v in x.items() if isinstance(x, dict) else enumerate(x):
            put = lambda new: {**x, k: new} if isinstance(x, dict) else [*x[:k], new, *x[k + 1:]]  # noqa: B023, E731
            if isinstance(v, (dict, list)):
                yield from ((where, what, put(new)) for where, what, new in self.damaged(v, f"{at}.{k}"))
            if isinstance(v, list) and v:
                yield from ((f"{at}.{k}", what, put(new)) for what, new in (("лишняя", alien(v)), ("повтор", [*v, v[0]]), ("пропала", v[:-1]), ("опустел", [])))
            elif isinstance(v, bool) or isinstance(v, (int, str)) and v != "":
                yield f"{at}.{k}", "другое значение", put(not v if isinstance(v, bool) else v + 1 if isinstance(v, int) else "Чужой" + v)

    def test_other_lists(self) -> None:
        """Любая порча любого поля. Чего сверка не видит, перечислено здесь и в README."""
        blind = {"graph resolve": r"\.state|providers.*", "diagnostics snippet": r"\.message|\.range\..*"}
        for unit, args, data, seen in self.samples():
            self.assertEqual(self.wrong(unit, args, data, seen), [], unit)
            for where, what, bad in self.damaged(data):
                if not re.search(f"({blind.get(unit, 'нет таких')})$", where):
                    with self.subTest(unit, where=where, what=what):
                        self.assertNotEqual(self.wrong(unit, args, bad, seen), [])

    def test_unusual_but_true(self) -> None:
        """Об усечении сказано только причиной, а причины, почему у узла нет места, нет. Без причины и без имени - ошибка."""
        cut_ = lambda *codes: {"result": {"findings": [], "counts": {"error": 4}}, "freshness": {"completeness": {"status": "partial" if codes else "complete", "reasons": [{"code": c} for c in codes]}}}  # noqa: E731
        self.assertEqual(self.wrong("diagnostics snippet", {"code": "А = А;", "max_output_tokens": 100}, cut_("output_budget")), [])
        self.assertNotEqual(self.wrong("diagnostics snippet", {"code": "А = А;"}, cut_("output_budget")), [], "усечение без предела — ошибка")
        self.assertNotEqual(self.wrong("diagnostics snippet", {"code": "А = А;", "max_output_tokens": 100}, cut_()), [])
        unit, args, data, _ = self.samples()[0]
        for key, bad in (("location_unavailable", False), ("name", True)):
            x = copy.deepcopy(data)
            x["result"]["nodes"][0][key] = None
            self.assertEqual(bool(self.wrong(unit, args, x)), bad, key)
        missing_list = self.wrong("graph resolve", {"query": "Менеджер", "top": 12}, {"result": {"query": "Менеджер", "total": 0}})
        self.assertTrue(any("mdo/Role/Менеджер" in x for x in missing_list), missing_list)
        self.assertEqual(self.wrong("graph resolve", {"query": "result_cap"}, {"result": {"query": "result_cap", "total": 0, "candidates": [], "truncated": False}}), [])
        self.assertTrue(self.wrong("graph resolve", {"query": "Менеджер", "top": 12}, {"result": {"query": "Менеджер", "total": 0, "preview": {"truncated": True}}}))
        n_mods = len(rows.worlds()["dump"].names("CommonModule"))
        self.assertTrue(self.wrong("metadata info", {}, {}, text=f"- Всего объектов метаданных: {n_mods}\n- Общие модули: 999\n- ОбщиеМодули: {n_mods}\n"))
        self.assertTrue(self.wrong("metadata info", {}, {}, text=f"- Всего объектов метаданных: {n_mods}\n- ВсегоОбъектовМетаданных: 999\n- Общие модули: {n_mods}\n"))

    def test_row_twice_foreign_or_missing(self) -> None:
        """Числа ответа строку повторили, и видна ошибка только по самой строке. Рядом - верный ответ с лишним полем или строкой."""
        good = {unit: (args, data) for unit, args, data, _ in self.samples()}
        args, data = good["graph resolve"]
        one = data["result"]["candidates"][0]
        found = lambda *rows_: self.wrong("graph resolve", args, {"result": {**data["result"], "candidates": list(rows_), "total": len(rows_)}})  # noqa: E731
        other = {"display": "Пересчитать", "match": "exact", "category": "platform", "provider": "module_members", "address": {"syntax_help": {"name": "Пересчитать"}}}
        self.assertEqual(found({**one, "new": 1}, other), [])
        for twice in ({**one, "match": "name"}, {**other, "category": "method"}):
            self.assertRegex(str(found(one, other, twice)), "candidates: повтор")
        self.assertEqual(found(other), ["нет кандидата method/common/Цены/Пересчитать"])

        args, data = good["graph callers"]
        sites = [e["call_sites"][0] for e in data["result"]["edges"]]
        for site, bad in (({**sites[0], "new": 1}, False), (sites[2], True)):
            x = copy.deepcopy(data)
            x["result"]["edges"][0]["call_sites"] = [site]
            self.assertEqual("в другом методе" in str(self.wrong("graph callers", args, x)), bad)
        x["result"]["nodes"].append({**x["result"]["nodes"][0], "signature": None})
        self.assertRegex(str(self.wrong("graph callers", args, x)), "nodes: повтор")

    def test_candidates_known_for_sure(self) -> None:
        """Табличная часть, метод и модуль обязаны найтись. Узлов, которых в графе нет, не требуем. Модуль, названный по файлу, вправе называться и иначе."""
        w = rows.worlds()["dump"]
        lost = lambda query, *ids, stand="dump", **more: {x.split()[-1] for x in self.wrong("graph resolve", {"query": query}, {"result": {"candidates": [{"id": i, "display": i, "match": "name", "address": {"graph_id": i}} for i in ids], "total": len(ids), **more}}, stand=stand) if "нет кандидата" in x}  # noqa: E731
        every = {i for i in w.drawn if "видыцен" in i.casefold()}
        self.assertEqual({i.split("Enum/ВидыЦен")[0] for i in every}, {"module/manager/", "method/manager/"})
        self.assertEqual([lost("ВидыЦен", *every), lost("ВидыЦен", *every - {"module/manager/Enum/ВидыЦен"}), lost("ВидыЦен", truncated=True, total=99)], [set(), {"module/manager/Enum/ВидыЦен"}, set()])
        self.assertTrue(any(i.startswith("tabular_section/") for i in lost("ЗаказПокупателя")))
        for query, part in (("ФормаСписка", "Forms/ФормаСписка"), ("ОткрытьДосье", "Commands/ОткрытьДосье"), ("Обмен/", "HTTPServices/Обмен"), ("Помощник", "Bots/Помощник")):
            self.assertTrue(any(i.startswith("module/file/") and part in i for i in lost(query)), query)
            self.assertFalse(any("/file/" in i for i in lost(query, *(i.replace("/file/src/cf/", "/new/") for i in w.drawn))), query)
        named = lambda i, path: {"id": i, "display": i.split("/")[-1], "match": "substring", "address": {"graph_id": i, "location": {"root_id": "", "path": path}}}  # noqa: E731
        path = "Catalogs/Контрагенты/Commands/ОткрытьДосье/Ext/CommandModule.bsl"
        method = next(i for i in w.drawn if i.startswith("method/file/") and path in i).split("::")[1]
        for sort, clean in (("command", True), ("form", True), ("unknown", False), ("common", False)):
            both = [named(f"module/{sort}/Catalog/Контрагенты/ОткрытьДосье", path), named(f"method/{sort}/Catalog/Контрагенты/ОткрытьДосье/{method}", path)]
            said = self.wrong("graph resolve", {"query": "ОткрытьДосье"}, {"result": {"candidates": both, "total": 2}})
            self.assertEqual(not [x for x in said if "/file/" in x or "узла" in x], clean, said)
        own = {i for i in w.drawn if "/file/" in i and "открытьдосье" in i.casefold()}
        self.assertEqual({i.split("/")[0] for i in own}, {"module", "method"})
        for i in own:
            self.assertEqual({x for x in lost("ОткрытьДосье", *own - {i}) if "/file/" in x}, {i}, "другой узел того же файла пропажу не прикрывает")
        self.assertEqual([lost(q, stand=s) for q, s in (("Партии", "dump"), ("ЖурналПродаж", "dump"), ("МетодВ1251", "odd"), ("НетТакого", "dump"))], [set()] * 4)

    def test_attribute_of_another_object(self) -> None:
        """Спросили «Вид.Имя»: реквизит с таким именем у другого объекта того же вида не подходит."""
        ask = lambda query, node, name, how: any("не подходит" in x for x in self.wrong("symbol_info", {"symbol": query}, {"candidates": [{"id": node, "display": name, "match": how, "address": {"graph_id": node}}]}))  # noqa: E731
        for how in ("exact", "prefix", "substring"):
            self.assertEqual([ask("Справочник.Склады", "mdo/Catalog/Склады", "Склады", how), ask("Справочник.Склады", "attribute/Catalog/Договоры/Склады", "Склады", how)], [False, True], how)
        self.assertEqual([ask("Справочник.Склад", "mdo/Catalog/Склады", "Склады", "prefix"), ask("Справочник.Договоры.Номер", "attribute/Catalog/Договоры/Номер", "Номер", "exact")], [False, False])

    def test_words_of_the_project_are_not_a_mark(self) -> None:
        """«Обрезаны» и «урезаны» в самом исходнике или тексте ошибки не значат, что ответ неполон."""
        whole = lambda text: rows.entire(Answer("dump", "query execute", {}, {"kind": "ok", "text": text, "sc": None, "ms": 1}, []))  # noqa: E731
        self.assertEqual([whole(x) for x in ("Строки обрезаны справа", "Права урезаны", "Ответ урезан под max_output_tokens=300", "-- ответ усечён", "3 строки не помещаются")], [True, True, False, False, False])

    def test_cut_needs_a_reason(self) -> None:
        """Пометка «урезан» прощает пропажу строк. Верим ей, если предел просили, ответ велик или строк столько, сколько приходит по умолчанию."""
        file = lambda args, **more: any("предела не просили" in x for x in self.wrong("diagnostics file", args, {"result": {"findings": [], "counts": {"error": 1}, "truncated": True, **more}}))  # noqa: E731
        self.assertEqual([file({}), file({"max_findings": 1}), file({"max_output_tokens": 300}), file({}, new="а" * rows.ROOMY), file({}, truncated=False, preview_truncated=True)], [True, False, False, False, False])
        some = lambda n: any("предела" in x for x in self.wrong("graph resolve", {"query": "с"}, {"result": {"candidates": [{"id": str(i)} for i in range(n)], "total": 99, "truncated": True}}))  # noqa: E731
        self.assertEqual([some(19), some(20)], [True, False])
        names = lambda n, **more: any("предела" in x for x in self.wrong("symbol_info", {"symbol": "С"}, {"candidates": [{"id": str(i)} for i in range(n)], "truncated": True, **more}))  # noqa: E731
        self.assertEqual([names(19), names(20), names(0, members=[{"name": str(i)} for i in range(20)])], [True, False, True], "предел у кандидатов, а не у состава")
        nothing = lambda query: any("предела" in x for x in self.wrong("search search_code", {"query": query}, {"hits": [], "total": 1, "shown": 0, "truncated": True}, stand="odd"))  # noqa: E731
        self.assertEqual([nothing("МетодСДлиннойСтрокой"), nothing("МетодСCRLF")], [False, True])
        self.assertNotIn("предела", str(self.wrong("syntax_help", {"name": "Добавить"}, {"status": "budget_exhausted", "budget_exhausted": True, "matches": []})))
        said = {"mode": "ok", "path": "/query", "body": {"query": "ВЫБРАТЬ 1", "limit": 1}}  # усекла сама база
        self.assertNotIn("предела", str(self.wrong("query execute", {"query": "ВЫБРАТЬ 1"}, None, [said], text="## Результат запроса (1 записей, результат усечён)\n")))

    def test_answers_agree(self) -> None:
        """Числа одного вопроса при разных пределах и число объектов в сводке и в дереве: по одному ответу такая ошибка не видна."""
        def fails(*answers: tuple) -> list[str]:
            lab = Lab(None, [])
            lab.calls = {str(i): Answer("dump", unit, args, {"kind": "ok", "text": text, "sc": data, "ms": 1}, []) for i, (unit, args, data, text) in enumerate(answers)}
            rows.across(lab)
            self.assertEqual(len(lab.checks), len(rows.COMPARED) + 1, "проверка есть всегда: исчезнувшая останавливает выпуск")
            return [c["id"] for c in lab.checks if c["status"] == "fail"]
        self.assertEqual(fails(), [])
        full = {"total": 3, "in_total": 3, "by_kind": {"call": 2, "weaving": 1}, "by_provenance": {"resolved": 3}}
        ask = lambda more={}, **args: ("graph callers", {"id": PRICE, **args}, {"result": {**full, "returned": 1, **more}}, "")  # noqa: E731, B006
        self.assertEqual(fails(ask(), ask({"new": 5, "by_kind": {"weaving": 1, "call": 2}}, max_nodes=1), ask({"total": 9}, depth=2)), [], "новое поле и другой вопрос")
        self.assertEqual([fails(ask(), ask({"total": 2, **mark}, max_nodes=1)) for mark in ({"total_is_lower_bound": True}, {"total_exact": False})], [[], []], "о неточном числе сказано")
        self.assertEqual([fails(ask(), ask({"total": 2, **mark}, max_nodes=1)) for mark in ({"total_is_lower_bound": False}, {"total_exact": True})], [["rows.graph callers.numbers"]] * 2)
        for more in ({"total": 4}, {"in_total": 4}, {"by_kind": {"call": 10}}, {"by_provenance": {"inferred": 3}}):
            self.assertEqual(fails(ask(), ask(more, max_nodes=1)), ["rows.graph callers.numbers"], more)
        code = lambda n, **args: ("diagnostics snippet", {"code": "А = А;", **args}, {"result": {"counts": {"error": n}}}, "")  # noqa: E731
        self.assertEqual([fails(code(1), code(n, max_findings=1)) for n in (1, 2)], [[], ["rows.diagnostics snippet.numbers"]])
        both = lambda n, k: fails(("metadata info", {"action": "info"}, None, f"- Роли: 1\n- Всего объектов метаданных: {n}\n- Новое: 7\n"), ("metadata tree", {}, None, f"| Категория | Количество |\n|---|---|\n| Роль | 1 |\n| Документ | {k} |\n"))  # noqa: E731
        self.assertEqual([both(3, 2), both(2, 2)], [[], ["rows.metadata.totals"]])

    def test_known_defects_do_not_hide_new_ones(self) -> None:
        """Дефекты 0.4.10 (#1231) названы своими проверками, общая сверка их терпит, а новую порчу того же ответа видит."""
        extra = "| Предопределенный | Булево |\n| ИмяПредопределенныхДанных | Строка |\n"
        more = lambda t, row, n: re.sub(r"## Реквизиты \((\d+)\)", lambda x: f"## Реквизиты ({int(x[1]) + n})", t, count=1).replace("| Префикс |", row + "| Префикс |") if "ПланОбмена" in t else t  # noqa: E731
        ids = r"card\.(ExchangePlan\.Филиалы|exchange_plan\.standard)"
        for row, n, want in (("", 0, ("pass", "pass")), (extra, 2, ("pass", "fail")), (extra + "| Чужой | Строка(7) |\n", 3, ("fail", "fail"))):
            got = self.statuses(checks.objects, ids, lambda t: more(t, row, n))  # noqa: B023
            self.assertEqual((got["card.ExchangePlan.Филиалы"], got["card.exchange_plan.standard"]), want, row)

        attr = lambda name, shown: {"member_kind": "attribute", "kind": "Реквизит", "name": name, "type": shown}  # noqa: E731
        plan = {"symbol": "ПланОбмена.Филиалы", "container": {"kind": "ПланОбмена", "name": "Филиалы"}, "members": [
            attr("Ссылка", "ПланОбмена.Филиалы"), attr("ПометкаУдаления", "Булево"), attr("Код", "Строка(9)"), attr("Наименование", "Строка(100)"), attr("ЭтотУзел", "Булево"), attr("Префикс", "Строка(50)"),
            attr("Предопределенный", "Булево"), attr("ИмяПредопределенныхДанных", "Строка")]}
        module = {"kind": "ОбщийМодуль", "name": "СBOM"}
        spot = lambda a, b, start: {"root_id": "", "path": "CommonModules/СBOM/Ext/Module.bsl", "module": module, "range": {"start_line": 0, "start_character": a, "end_line": 0, "end_character": b},  # noqa: E731
                                    "enclosing_range": {"start_line": 0, "start_character": start, "end_line": 2, "end_character": 12}}
        mark = {"symbol": "СBOM.МетодСBOM", "graph_id": "method/common/СBOM/МетодСBOM", "container": module, "kind": "function", "signature": "Функция МетодСBOM(Знач А) Экспорт", "definitions": [{"role": "base", "location": spot(9, 18, 1)}]}
        form = {"object": {"name": "др_Форма", "form": {"elements": [{"name": "ФормаКоманднаяПанель", "kind": "AutoCommandBar", "id": 4294967295}, {"name": "др_Поле", "kind": "InputField", "id": 1, "data_path": "Объект.др_Поле"}], "attributes": [{"path": ["Объект"]}],
                                                        "bindings": [{"owner": None, "event": "OnOpen", "call_type": k, "procedure": f"др_ПриОткрытии{n}"} for k, n in (("Before", "Перед"), ("After", "После"))] + [{"owner": "др_Печать", "event": "Action", "call_type": "Before", "procedure": "др_ПечатьПеред"}]}}}
        text = """# Форма: др_Форма\n\n## Реквизиты формы\n- Объект: Документ.ЗаказПокупателя\n\n## Элементы формы\n- ФормаКоманднаяПанель (AutoCommandBar, id=4294967295) DataPath=unknown\n- др_Поле (InputField, id=1) DataPath=Объект.др_Поле
\n## Привязки\n- form None.OnOpen → др_ПриОткрытииПеред (Before)\n- form None.OnOpen → др_ПриОткрытииПосле (After)\n- command Some("др_Печать").Action → др_ПечатьПеред (Before)\n"""
        for b, kind in zip(form["object"]["form"]["bindings"], ("form", "form", "command")):
            b["owner_kind"] = kind
        both = copy.deepcopy(form)
        both["object"]["form"]["bindings"].append({"owner": "др_Печать", "owner_kind": "command", "event": "Action", "call_type": "After", "procedure": "др_ПечатьПосле"})
        of = {"object_type": "Документ", "object_name": "ЗаказПокупателя", "form_name": "др_Форма", "root_id": "Доработки"}
        with self.subTest("исправленный ответ"):
            self.assertEqual(self.wrong("symbol_info", {"symbol": "ПланОбмена.Филиалы"}, {**plan, "members": plan["members"][:-2]}), [])
            self.assertEqual(self.wrong("symbol_info", {"symbol": "СBOM.МетодСBOM"}, {**mark, "definitions": [{"role": "base", "location": spot(8, 17, 0)}]}, stand="odd"), [])
            self.assertEqual(self.wrong("metadata form", of, both, stand="ext", text=text + '- command Some("др_Печать").Action → др_ПечатьПосле (After)\n'), [])
        for unit, args, data, stand, shown in (("symbol_info", {"symbol": "ПланОбмена.Филиалы"}, plan, "dump", ""), ("symbol_info", {"symbol": "СBOM.МетодСBOM"}, mark, "odd", ""), ("metadata form", of, form, "ext", text)):
            self.assertEqual(self.wrong(unit, args, data, stand=stand, text=shown), [], args)
            for where, what, bad in self.damaged(data):
                if not (what == "пропала" and where == ".members"):  # последним стоит тот самый лишний реквизит
                    with self.subTest(args, where=where, what=what):
                        self.assertNotEqual(self.wrong(unit, args, bad, stand=stand, text=shown), [])

    def test_known_issues_are_not_general_checks(self) -> None:
        """Красная и в прошлой версии проверка выпуск не останавливает, поэтому общая сверка известным дефектом быть не может."""
        self.assertEqual([i for e in scan.known() for i in e.get("checks", []) if i.startswith("rows.") or re.match(r"card\.[A-Z]", i)], [])

    def test_new_field_is_fine(self) -> None:
        def add(x: Any, new: Any) -> Any:
            if isinstance(x, list):
                return [add(i, new) for i in x]
            if not isinstance(x, dict) or x and all(type(v) is int for v in x.values()):  # счётчики by_kind и counts: новое имя в них - новая строка
                return x
            return {**{k: add(v, new) for k, v in x.items()}, "new_field": new}
        for unit, args, data, seen in self.samples():
            for new in ("", None, "x", 0, [], {}, [""], ["а", "а"], [{"name": ""}]):
                with self.subTest(unit, new=new):
                    self.assertEqual(self.wrong(unit, args, add(data, new), seen), [])
            for old in ("name", "code", "symbol", "display"):  # а известное поле пустым не бывает
                text = json.dumps(data, ensure_ascii=False)
                if f'"{old}": "' in text:
                    self.assertNotEqual(self.wrong(unit, args, json.loads(re.sub(rf'"{old}": "[^"]*"', f'"{old}": ""', text, count=1)), seen), [], (unit, old))

    def test_right_answers_of_the_release(self) -> None:
        """Верные ответы 0.4.10, которые легко принять за ошибку. Рядом - похожие, но неверные."""
        good = {unit: (args, data) for unit, args, data, _ in self.samples()}
        args, refs = good["references"]
        short = {**refs, "references": refs["references"][:1], "completeness": {"status": "partial", "reasons": [{"code": "output_budget"}]}}
        self.assertEqual(self.wrong("references", {**args, "max_output_tokens": 150}, short), [])
        self.assertEqual(self.wrong("references", {**args, "limit": 1}, {**short, "completeness": {"status": "partial", "reasons": [{"code": "result_cap"}]}}), [])
        self.assertNotEqual(self.wrong("references", args, {**short, "completeness": {"status": "complete", "reasons": []}}), [])
        tree = lambda text: self.wrong("metadata tree", {"filter": "Документ", **({"max_output_tokens": 100} if "усечено" in text else {})}, None, text=text)  # noqa: E731
        self.assertEqual(tree("# Документы (2)\n- Оплата\n-- усечено под max_output_tokens --\n"), [])
        self.assertNotEqual(tree("# Документы (2)\n- Оплата\n"), [])
        self.assertNotEqual(tree("# Документы (2)\n- Чужой\n-- усечено под max_output_tokens --\n"), [])

        modules = len(set(rows.worlds()["odd"].owners.values()))
        view = lambda n, *why: self.wrong("graph overview", {"top": 1}, {"completeness": {"reasons": [{"code": w} for w in why]}, "result": {"modules": n, "top_by_centrality": [{"id": "method/common/СCRLF/МетодСCRLF"}]}}, stand="odd")  # noqa: E731
        self.assertEqual(view(modules), [])
        self.assertEqual(view(modules - 2, "unreadable_files"), [])
        self.assertNotEqual(view(modules - 2), [])
        self.assertNotEqual(view(modules + 1, "unreadable_files"), [])

        me, item, attr = "attribute/Document/ЗаказПокупателя/Контрагент", "form_item/Document/ЗаказПокупателя/ФормаДокумента/Контрагент", "mdo/Document/ЗаказПокупателя"
        bound = lambda a, b="data_binding": {"result": {"edges": [{"from": a, "kind": b, "provenance": "resolved"}, {"from": attr, "kind": "contains", "provenance": "resolved"}], "nodes": [{"id": a}, {"id": attr}], "returned": 2, "total": 2}}  # noqa: E731
        self.assertEqual(self.wrong("graph callers", {"id": me}, bound(item)), [])
        self.assertNotEqual(self.wrong("graph callers", {"id": me}, bound(item.replace("Контрагент", "Срочный"))), [])
        self.assertNotEqual(self.wrong("graph callers", {"id": me}, bound(item, "contains")), [])

        used = lambda n: {"symbol": "ОбщегоНазначения.ПриЗаписиСправочника", "graph_id": "method/common/ОбщегоНазначения/ПриЗаписиСправочника", "kind": "procedure", "signature": "Процедура ПриЗаписиСправочника(Источник, Отказ) Экспорт", "usages": {"count": n, "top_modules": []}}  # noqa: E731
        self.assertEqual(self.wrong("symbol_info", {"symbol": "ОбщегоНазначения.ПриЗаписиСправочника", "include": ["usages"]}, used(3)), [])  # три подписки, вызовов нет
        self.assertNotEqual(self.wrong("symbol_info", {"symbol": "ОбщегоНазначения.ПриЗаписиСправочника", "include": ["usages"]}, used(4)), [])
        self.assertNotEqual(self.wrong("symbol_info", {"symbol": "ОбщегоНазначения.ПриЗаписиСправочника", "include": ["usages"]}, used(0)), [])

        rows_ = [{"kind": "Реквизит", "member_kind": "attribute", "name": n, "type": t} for n, t in (("Количество", "Число(15, 2)"), ("Номенклатура", "Справочник.Номенклатура"), ("Цена", "Число(15, 2)"))]
        part = {"symbol": "Документ.ЗаказПокупателя.Товары", "kind": "tabular section", "container": {"kind": "Документ", "name": "ЗаказПокупателя"}, "members": rows_}
        self.assertEqual(self.wrong("symbol_info", {"symbol": part["symbol"]}, part), [])
        self.assertNotEqual(self.wrong("symbol_info", {"symbol": part["symbol"]}, {**part, "members": rows_[1:]}), [])
        self.assertNotEqual(self.wrong("symbol_info", {"symbol": part["symbol"]}, {**part, "members": [*rows_, {**rows_[0], "name": "Контрагент"}]}), [])

        code, issue = {"code": "А = = 1;"}, {"compilation_status": "invalid", "issues": [{"message": "м"}]}
        check = lambda data: self.wrong("execute check", code, data, [{"mode": "ok", "path": "/check-syntax", "body": code}])  # noqa: E731
        self.assertEqual(check(issue), [])
        self.assertNotEqual(check({**issue, "issues": []}), [])
        self.assertNotEqual(check({**issue, "compilation_status": "valid"}), [])

        args, found = good["search search_code"]
        self.assertEqual(self.wrong("search search_code", {"query": "Функция Курс"}, found), [])
        self.assertNotEqual(self.wrong("search search_code", {"query": "Подсистема Склад"}, found), [])

    def test_next_release(self) -> None:
        """Ответы, какими они станут, когда исправят описанное в known_issues.json: общая сверка их принимает, а порчу рядом видит."""
        def ask(unit: str, args: dict, good: Any, *bad: Any, seen: Any = (), stand: str = "dump", text: str = "") -> None:
            said = lambda x: self.wrong(unit, args, None if isinstance(x, str) else x, seen, stand, x if isinstance(x, str) else text)  # noqa: E731
            with self.subTest(unit, **{f"_{k}": v for k, v in args.items()}):
                self.assertEqual(said(good), [])
                self.assertEqual([x for x in bad if not said(x)], [])

        def but(x: Any, *path: Any, **new: Any) -> Any:
            """Копия ответа, где по этому пути поля другие."""
            out = at = copy.deepcopy(x)
            for p in path:
                at = at[p]
            at.update(new)
            return out
        spot = lambda path, line, a, b, root="": {"root_id": root, "path": path, "range": {"start_line": line, "start_character": a, "end_line": line, "end_character": b}}  # noqa: E731

        # дерево: у расширения свой раздел, и заимствованный объект стоит в двух
        names = checks.model_names("CommonModule")
        base = f"## Базовая конфигурация Проверочная\n\n# ОбщиеМодули ({len(names)})\n\n" + "".join(f"- {n} [Сервер]\n" for n in names)
        more = "\n## Расширение Доработки\n\n# ОбщиеМодули (2)\n\n- ОбщегоНазначения  [ObjectBelonging=Adopted]\n- др_Цены [Сервер]\n"  # признаков у заимствованного нет, пробела два
        ask("metadata tree", {"filter": "ОбщийМодуль"}, base + more, base + more + more, base + more.replace(" [ObjectBelonging=Adopted]", ""), base + more + "- Чужой\n", base + more.replace("- др_Цены [Сервер]\n", ""),
            base + more.replace("- др_Цены [Сервер]\n", "").replace("(2)", "(1)"), base + more.replace("др_Цены [Сервер]", "др_Цены [Сервер] [ObjectBelonging=Adopted]"), base.replace("- Цены [Сервер]\n", "") + more, base + more.replace("Доработки", "Чужое"), base + more.replace("(2)", "(3)"), base + more.replace("ОбщиеМодули", "Документы"),
            *(base + more + again for again in ("\n# ОбщиеМодули (2)\n", "\n## Базовая конфигурация Проверочная\n", "\n## Расширение Доработки\n", "\n## Расширение Чужое\n")), stand="ext")
        said = self.wrong("metadata tree", {"filter": "ОбщийМодуль"}, None, stand="ext", text=base + more.replace("- др_Цены [Сервер]\n- ", "- ").replace("- ОбщегоНазначения ", "- др_Цены [Сервер]\n- Обще го "))
        self.assertTrue(said)
        self.assertEqual(self.wrong("metadata tree", {"filter": "ОбщийМодуль"}, None, stand="ext", text=(base + more).replace(" [Сервер]", " ")), [], "у модуля нет признаков")
        self.assertEqual([x for x in said if "а в выгрузке" in x], [], "пометка неузнанной строки приписана соседней")
        for word in ("Общий модуль", "ОбщиеМодули", "CommonModule", "commonmodules"):  # вид можно назвать по-разному
            ask("metadata tree", {"filter": word}, base + more, base + more + "- Чужой\n", base + more + "- др_Цены [Сервер]\n", stand="ext")
        found = "## Базовая конфигурация Проверочная\n\n# ОбщиеМодули (1)\n\n- ОбщегоНазначения [Сервер]\n\n## Расширение Доработки\n\n# ОбщиеМодули (1)\n\n- ОбщегоНазначения  [ObjectBelonging=Adopted]\n"
        ask("metadata tree", {"filter": "Назнач"}, found, found + "- ОбщегоНазначения\n", found + "- Чужой\n", stand="ext")

        # граф: метод вызывает задание, перехватчик вызывает исходный метод
        me = "method/common/ОбщегоНазначения/ОкруглитьСумму"
        link = lambda end, kind, way="from", **kw: {"result": {"nodes": [{"id": end}], "edges": [{way: end, "kind": kind, "provenance": "resolved", **kw}], "returned": 1, "total": 1}}  # noqa: E731
        ask("graph callers", {"id": me, "edge_kinds": ["scheduled_job"]}, link("mdo/ScheduledJob/ЗагрузкаКурсов", "scheduled_job"), link("mdo/ScheduledJob/Чужое", "scheduled_job"), link("mdo/Catalog/Склады", "scheduled_job"),
            *(link("mdo/ScheduledJob/ЗагрузкаКурсов", k) for k in ("query_ref", "event_subscription", "unknown")), but(link("mdo/ScheduledJob/ЗагрузкаКурсов", "scheduled_job"), "result", "edges", 0, provenance="visibility_blocked"))
        ask("graph callees", {"id": me}, {"result": {"nodes": [], "edges": [], "returned": 0, "total": 0}}, link("mdo/ScheduledJob/ЗагрузкаКурсов", "scheduled_job", "to"))
        hook = "method/common/ОбщегоНазначения/др_ОкруглитьСумму"
        ask("graph callers", {"id": me, "edge_kinds": ["weaving"]}, link(hook, "weaving"), link(hook, "query_ref"), link(hook, "unknown"), link("method/common/Цены/Курс", "weaving"), stand="ext")
        ask("graph callees", {"id": me}, {"result": {"nodes": [], "edges": [], "returned": 0, "total": 0}}, link(hook, "weaving", "to"), stand="ext")
        for text, line in (("строка 2, позиция 1: Ожидалось", 2), ("2:3 Ожидалось", 2), ("1:2 Ожидалось", 1), ("Ожидалось 2:3", None)):
            self.assertEqual(checks.told_line(f"Локальная проверка\n  [QueryParseError] {text}\n"), line, text)
        for query, fits in (("Продажи", True), ("Розн", True), ("Склад", False)):  # у вложенной подсистемы имя может быть полным путём
            found = rows.candidates({"query": query, "candidates": [{"display": "Продажи.Subsystem.Розница", "match": "prefix"}], "total": 1}, query, rows.worlds()["dump"])
            self.assertEqual(any("не подходит" in x for x in found), not fits, query)
        for query, fits in (("Подсистема.Продажи", True), ("Subsystem.Продажи", True), ("Подсистема.Склад", False), ("Роль.Продажи", False)):  # в запросе есть вид, а в имени его нет
            for match in ("prefix", "substring"):
                part = {"id": "mdo/Subsystem/Продажи.Subsystem.Розница", "display": "Продажи.Subsystem.Розница", "match": match, "address": {"graph_id": "mdo/Subsystem/Продажи.Subsystem.Розница"}}
                found = rows.candidates({"candidates": [part], "total": 1}, query, rows.worlds()["dump"])
                self.assertEqual(any("не подходит" in x for x in found), not fits, f"{query} {match}")
        for folder, fits in (("DefinedTypes", True), ("HTTPServices", False)):  # объект может быть назван только своим файлом, без номера узла
            place = {"display": "Владелец", "match": "exact", "address": {"location": {"path": f"{folder}/Владелец.xml", "root_id": ""}}}
            found = rows.candidates({"candidates": [place], "total": 1}, "ОпределяемыйТип.Владелец", rows.worlds()["dump"])
            self.assertEqual(any("не подходит" in x for x in found), not fits, folder)
        for i, known in (("method/common/Цены/Курс", True), ("routine/common/Цены/Курс", True), ("unknown", False), ("unknown/", False), ("unknown/common/Цены/Курс", False), ("routine/common/Цены/Чужой", False), ("method/common/Цены/Склад", False)):
            self.assertEqual(bool(rows.worlds()["dump"].there(i)), known, i)
        for kind, known in (("call", True), ("routine_call", True), ("unknown", False), ("", False), (None, False)):
            self.assertEqual(bool(rows.worlds()["dump"].linked(kind, PRICE, "method/common/Цены/Курс")), known, kind)
        self.assertEqual([bool(self.wrong("metadata info", {}, None, text=f"# Конфигурация: Имя\n\n- Поставщик: {x}\n- Всего объектов метаданных: 0\n")) for x in ("Пример & Ко", "", "—", "unknown", "Чужой")], [False, True, True, True, True])
        counted = lambda name, n: any("а их" in x for x in self.wrong("metadata info", {}, None, text=f"- {name}: {n}\n- Всего объектов метаданных: {n}\n"))  # noqa: E731
        self.assertEqual([counted(k, n) for k, n in (("Общие модули", 6), ("Общие модули", 5), ("HTTP-сервисы", 1), ("HTTP-сервисы", 2), ("Новое", 5))], [False, True, False, True, False])
        summed = lambda n, more="": any("по видам" in x for x in self.wrong("metadata info", {}, None, text=f"- Роли: 1\n- Регистры: 4\n- Всего объектов метаданных: {n}\n{more}"))  # noqa: E731
        self.assertEqual([summed(5), summed(6), summed(5, "- Подсистем верхнего уровня: 1\n"), summed(4, "- Подсистем верхнего уровня: 1\n"), summed(6, "- Форм: 7\n"), summed(6, "- Боты: 1\n")], [False, True, False, True, True, False], "новая строка с числом - не вид объектов либо как раз недостающий")
        site = lambda a, b: {"call_sites_total": 1, "call_sites": [{**spot("CommonModules/ОбщегоНазначения/Ext/Module.bsl", 3, a, b, "src/cfe/Доработки")}]}  # noqa: E731
        line = rows.worlds()["ext"].texts["src/cfe/Доработки", "CommonModules/ОбщегоНазначения/Ext/Module.bsl"].split("\n")[3]
        good = site(line.index("ПродолжитьВызов"), line.index(";"))
        ask("graph callees", {"id": hook, "call_sites": True}, link(me, "call", "to", **good), link(me, "call", "to", **site(0, 3)), link(me, "call", "to", **{**good, "call_sites_total": 2}), link("method/common/Цены/Курс", "call", "to", **good), stand="ext")

        usages = lambda count, *top: {"symbol": "ОбщегоНазначения.ОкруглитьСумму", "graph_id": me, "usages": {"graph_id": me, "count": count, "top_modules": list(top)}}  # noqa: E731
        shop, job = {"module": "ОбщийМодуль.РаботаСЗаказами", "count": 1}, {"module": "РегламентноеЗадание.ЗагрузкаКурсов", "count": 1}
        for good in (usages(1, shop), usages(2, shop), usages(2, shop, job)):
            ask("symbol_info", {"symbol": "ОбщегоНазначения.ОкруглитьСумму", "include": ["usages"]}, good, usages(1), usages(0), usages(3, shop, job), usages(2, shop, {**job, "module": "РегламентноеЗадание.Чужое"}))

        # сводка: при большом top показаны все, на кого кто-то указывает
        w = rows.worlds()["dump"]
        top = [{"id": b} for b in sorted({b for (kind, _, b), (_, sure) in w.links.items() if sure and kind != "contains"})]
        ask("graph overview", {"top": 500}, {"result": {"top_by_centrality": top}}, {"result": {"top_by_centrality": top[1:]}}, {"result": {"top_by_centrality": []}})

        # ссылки на объект и слово целиком: пропажа строк вместе со счётчиками
        places = [(key, at, kind) for key, at, kind, sure in w.mentions(w.thing("Document", "Оплата")) if sure]
        refs = lambda found: {"symbol": "Документ.Оплата", "references": [{"kind": kind, "location": spot(key[1], *at[:2], at[3])} for key, at, kind in found], "total": len(found),  # noqa: E731
                              "files": [{"location": {"root_id": "", "path": p}, "count": n} for p, n in Counter(key[1] for key, _, _ in found).items()]}
        self.assertGreater(len(places), 2)
        ask("references", {"symbol": "Документ.Оплата"}, refs(places), refs(places[:-1]), refs(places[1:]), refs([]))
        args, found = next((x[1], x[2]) for x in self.samples() if x[0] == "search search_code")
        first = found["hits"][0]
        ask("search search_code", args, found, {"hits": [], "total": 0, "shown": 0}, {"hits": found["hits"][:1], "total": 1, "shown": 1}, *(but(found, "hits", 0, **x) for x in (
            {"kind": "unknown"}, {"graph_id": "unknown"}, {"graph_id": "unknown/"}, {"graph_id": "routine/common/Нет/Нет"}, {"graph_id": "routine/common/Запуск/Прямо"}, {"snippet": "\n".join(s[:6] for s in first["snippet"].split("\n"))}, {"snippet": re.sub(".+", "", first["snippet"])},
            {"snippet": re.sub(".+", "…", first["snippet"])}, {"snippet": re.sub("(?m)^(.{6}).*", r"\1…", first["snippet"])})))
        ask("search search_code", args, but(found, "hits", 0, graph_id=first["graph_id"].replace("method/", "routine/")), but(found, "hits", 0, graph_id="routine/"))
        long = "\tА = \"" + "слово " * 40 + "\";"
        for good in (long, long[:90] + "…", long[:90] + "...", "…" + long[50:120] + "…", "…" + long[-90:]):
            self.assertTrue(rows.excerpt(good, long), good)
        for bad in ("", "…", long[:90], long[50:120], "…чужое…", long[:90] + "…чужое", long[-90:] + "…" + long[:30]):
            self.assertFalse(rows.excerpt(bad, long), bad)

        # место замечания указывает на названное в нём имя, место находки - на слово в своём методе
        note = lambda code, message, line, a, b: {"results": [{"backend": "workspace_semantics", "diagnostics": [{"code": code, "message": message, "start_line": line, "start_column": a, "end_line": line, "end_column": b}]}]}  # noqa: E731
        lost = "Поле «Нет» не найдено"
        with mock.patch.object(self, "RULES", {"UnknownFieldInQuery", "QueryParseError"}):
            ask("query validate", {"query": "ВЫБРАТЬ\n\tТ.Нет\nИЗ Справочник.Склады КАК Т"}, note("UnknownFieldInQuery", lost, 1, 3, 6), note("UnknownFieldInQuery", lost, 2, 3, 6), note("UnknownFieldInQuery", lost, 1, 1, 4), note("UnknownFieldInQuery", lost, 7, 3, 6), text="  [UnknownFieldInQuery] м")
            ask("query validate", {"query": "ВЫБРАТЬ 1 ИЗ"}, note("QueryParseError", "После «ИЗ» нет имени таблицы", 0, 12, 12), note("QueryParseError", "После «ИЗ» нет имени таблицы", 1, 12, 12), text="  [QueryParseError] м")
        path = "CommonModules/Запуск/Ext/Module.bsl"
        find = lambda line, a, b: {"result": {"findings": [{"code": "SelfAssign", "message": "м", "severity": "warning", "graph_id": "method/common/Запуск/Прямо", "location": spot(path, line, a, b),  # noqa: E731
                                                            "range": {"start_line": line, "start_column": a, "end_line": line, "end_column": b}}], "counts": {"warning": 1}}}
        ask("diagnostics file", {"path": path, "root_id": ""}, find(1, 1, 5), find(5, 1, 5), find(1, 3, 5))

        # карточка: раздел, которого сканер не знает, и часть вместо целого
        part = "# Документ.Оплата\n\n## Реквизиты (6)\n\n| Имя | Тип |\n|---|---|\n| Сумма | Число(15, 2) |\n| Дата | ДатаВремя |\n| … ещё 4 | |\n"
        card = lambda text, budget=200: self.wrong("metadata object", {"object_type": "Документ", "object_name": "Оплата", "max_output_tokens": budget}, {"object": {"name": "Оплата"}, "truncated": budget < 5000}, text=text)  # noqa: E731
        self.assertEqual(card(part + "\n## Движения (1)\n\n- РегистрНакопления.ТоварыНаСкладах\n"), [])
        self.assertEqual(card(part.replace("| Сумма |", "|  Сумма  |").replace("Оплата\n", "Оплата \n").replace("Реквизиты (6)", "Реквизиты  (6) ")), [], "лишние пробелы не порча")
        for bad in (part.replace("Сумма", "Чужой"), part.replace("ДатаВремя", "Булево"), part + "\n## Измерения (1)\n\n| Имя | Тип |\n|---|---|\n| Склад | Булево |\n"):
            self.assertNotEqual(card(bad), [])
        self.assertNotEqual(card(part, 50000), [])
        own = lambda line: card(part.replace("## Реквизиты", line + "\n\n## Реквизиты"))  # noqa: E731
        self.assertEqual(own("- Новое свойство: значение"), [])
        for line in ("- Чужой", "- Чужое:", "- : значение", "-", "- Синоним чужого: Оплата"):
            self.assertNotEqual(own(line), [], line)

        # карточка в малый бюджет: одни имена и сколько осталось; тип константы
        brief = "# Документ.Оплата\n\n## Реквизиты (2)\n- Сумма\n- Дата\n\nКарточка усечена под max_output_tokens (реквизитов: показано 2 из 6 (осталось 4))."
        self.assertEqual(card(brief), [])
        for bad in (brief.replace("Сумма", "Чужой"), brief.replace("Сумма", "Дата"), brief.replace("(2)", "(1)")):
            self.assertNotEqual(card(bad), [])
        less = {"object": {"name": "Оплата", "attributes": [{"name": "Сумма"}, {"name": "Дата"}]}, "truncated": True, "omitted_counts": {"attributes": {"shown": 2, "total": 6, "remaining": 4}}}
        ask("metadata object", {"object_type": "Документ", "object_name": "Оплата", "max_output_tokens": 200}, less, but(less, "omitted_counts", "attributes", shown=3), but(less, "omitted_counts", "attributes", remaining=3),
            but(less, "object", attributes=[{"name": "Сумма"}]), but(less, "object", attributes=[{"name": "Сумма"}, {"name": "Проведен"}]), text=brief)
        const = lambda name: {"object": {"name": "ОсновнойСклад", "mdo_type": "Constant", "constant_type": {"Ref": {"mdo_type": "Catalog", "name": name}}}}  # noqa: E731
        head = "# Константа.ОсновнойСклад\n\n- Синоним объекта [ru]: Основной склад\n\nТип: Справочник.Склады\n"
        ask("metadata object", {"object_type": "Константа", "object_name": "ОсновнойСклад"}, const("Склады"), const("Номенклатура"), head.replace("Склады", "Номенклатура"), text=head)
        self.assertEqual(self.wrong("metadata object", {"object_type": "Константа", "object_name": "ОсновнойСклад"}, None, text=head.replace("Тип: Справочник.Склады\n", "")), [], "0.4.10 типа не показывает")

        # дерево: те же объекты и в structuredContent; вид, которого в 0.4.10 не было
        rows_ = lambda *names: {"items": [{"category": "ОбщаяФорма", "name": n, "scope": "base"} for n in names], "truncated": False}  # noqa: E731
        ask("metadata tree", {"filter": "ОбщаяФорма"}, rows_("ФормаВопроса"), rows_("ФормаВопроса", "Чужая"), rows_("Чужая"), rows_(), text="# ОбщаяФорма (1)\n\n- ФормаВопроса\n")
        part = "# Справочник (1)\n\n- Договоры\n\n# Подсистема (1)\n\n- Продажи.Subsystem.Розница\n"
        ask("metadata tree", {"filter": "о"}, part, part + "- Чужая\n", part.replace("Договоры", "Догов"), part.replace("- Договоры\n", "- Договоры\n- Договоры\n"))
        kinds = {k.ru: len(w.names(en)) for en, k in m.KINDS.items() if w.names(en)}
        whole = f"# Имя - дерево метаданных\n\nВсего объектов: {sum(kinds.values())}\n\n| Категория | Количество |\n|---|---|\n" + "".join(f"| {k} | {n} |\n" for k, n in kinds.items())
        ask("metadata tree", {}, {"categories": kinds}, {"categories": {**kinds, "Справочник": 1}}, whole.replace("| Справочник | 5 |", "| Справочник | 4 |"), text=whole)

        total = {"symbol": "Справочник.Договоры.Сумма", "kind": "attribute", "container": {"kind": "Справочник", "name": "Договоры"}, "return_type": "Number(15, 2)"}
        ask("symbol_info", {"symbol": total["symbol"], "locale": "en"}, total, {**total, "return_type": "String(15)"}, {**total, "return_type": "Number(10, 2)"})
        course = lambda i: {"symbol": "Цены.Курс", "graph_id": i}  # noqa: E731
        ask("symbol_info", {"symbol": "Цены.Курс", "include": ["usages"]}, course("routine/common/Цены/Курс"), course("routine/common/Цены/Пересчитать"), course("unknown"))
        const = lambda x: {"symbol": "Константа.ОсновнойСклад", "kind": "metadata object", "container": {"kind": "Константа", "name": "ОсновнойСклад"}, "return_type": x}  # noqa: E731
        ask("symbol_info", {"symbol": "Константа.ОсновнойСклад"}, const("Справочник.Склады"), const("Справочник.Номенклатура"), const("Справочник.Чужой"))
        role = lambda i: {"status": "ambiguous", "total": 1, "candidates": [{"id": i, "display": "Менеджер", "match": "exact", "category": "metadata_object", "address": {"graph_id": i}}]}  # noqa: E731
        ask("symbol_info", {"symbol": "Роль.Менеджер"}, role("mdo/Role/Менеджер"), role("mdo/Catalog/Менеджер"))
        table = lambda cell: f"## Результат запроса (3 записей)\n\n| Наименование | Количество | Дата |\n|---|---|---|\n| {cell} | 2 | 2026-07-05T00:00:00 |\n| Стол письменный | 1.5 | 2026-07-06T00:00:00 |\n|  | true | — |\n"  # noqa: E731
        ask("query execute", {"query": "ВЫБРАТЬ 1"}, table("Кресло \\| офисное"), table("Кресло"), seen=[{"mode": "ok", "path": "/query", "body": {"query": "ВЫБРАТЬ 1", "limit": 100}}])
        self.assertEqual(self.wrong("query execute", {"query": "ВЫБРАТЬ 1"}, None, [{"mode": "ok", "path": "/query", "body": {"query": "ВЫБРАТЬ 1", "limit": 100}}], text=table("Кресло &#124; офисное")), [])

    def test_sweep(self) -> None:
        """Обход всех ответов прогона: у каждого инструмента своя проверка, разобранное раньше не повторяется, непонятный ответ - сбой, а не падение."""
        lab = Lab(None, [])
        for unit, args, data, seen in self.samples():
            lab.calls[unit] = Answer("live" if seen else "dump", unit, args, {"kind": "ok", "text": json.dumps(data, ensure_ascii=False), "sc": data, "ms": 1}, seen)
        rows.sweep(lab)
        self.assertEqual({c["id"]: c["status"] for c in lab.checks}, {f"rows.{u}.{'live' if s else 'dump'}" + (".Document" if u in ("symbol_info", "metadata object") else ""): "pass" for u, _, _, s in self.samples()})
        for unit, harm in (("references", lambda d: d["references"].append(d["references"][0])), ("graph callers", lambda d: d["result"]["edges"].append({"kind": 1}))):
            lab.checks.clear()
            harm(lab.calls[unit].sc)
            rows.sweep(lab)
            self.assertEqual([c["id"] for c in lab.checks if c["status"] == "fail" and unit in c["id"]], [f"rows.{unit}.dump"])
        for a in lab.calls.values():
            a.judged = True
        lab.checks.clear()
        rows.sweep(lab)
        self.assertEqual(lab.checks, [])

    def test_log_dates(self) -> None:
        """Поддельная база отбирает журнал по датам так же, как расширение: лишнее отбрасывает, невозможную дату отклоняет."""
        def count(**b: Any) -> int:
            code, body = fake1c.reply("/event-log", {"limit": 100, **b})
            return body["total"] if code == 200 else -code
        for given, want in (({}, 3), ({"date_from": "вчера"}, 3), ({"date_from": "05.07.26"}, 3), ({"date_from": "05.07.2026"}, -400), ({"date_to": "2026-13-01"}, -400),
                            ({"date_from": "2026-07-05"}, 2), ({"date_from": "2026-07-05T09:00:01"}, 1), ({"date_to": "2026-07-05"}, 1), ({"date_to": "20260705090000"}, 2), ({"date_from": "2026-08-01", "date_to": "2026-07-01"}, 0)):
            with self.subTest(given):
                self.assertEqual(count(**given), want)

    def test_refusal_is_not_an_answer(self) -> None:
        """Общий отказ вместо ответа не проходит ни одной проверки, даже той, что ищет отсутствие или отказ."""
        lab = Lab(None, [])
        lab.schema = {u: {"description": "", "params": {}, "required": []} for u in BASE}
        lab.call = lambda stand, unit, args=None, **_: Answer(stand, unit, args, {"kind": "refusal", "text": "Операция не выполнена. Причина: внутренняя ошибка", "sc": None, "ms": 1},  # type: ignore[method-assign]
                                                              [{"mode": "ok", "method": "POST", "path": "/query", "body": args, "auth": f"Администратор:{fake1c.PASSWORD}"}])
        checks.calls(lab)
        checks.live(lab)
        mask = r"calls\..*|live\.(auth|log_.*|table|newline|undefined)"
        self.assertEqual([c["id"] for c in lab.checks if re.fullmatch(mask, c["id"]) and c["status"] == "pass"], [])

    def test_editor(self) -> None:
        at = lambda name, line: {"uri": f"file:///p/src/cf/CommonModules/{urllib.parse.quote(name)}/Ext/Module.bsl", "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 5}}}  # noqa: E731
        good = {"initialize": {"capabilities": {}}, "textDocument/definition": [at("Цены", 10)], "textDocument/hover": {"contents": "Пересчитывает"}, "textDocument/references": [at("Запуск", n) for n in (1, 5, 6, 20)],
                "textDocument/documentSymbol": [{"name": "ПрограммныйИнтерфейс", "children": [{"name": x["name"]} for x in methods(m.M_PRICES)]}], "textDocument/completion": {"items": [{"label": x["name"]} for x in methods(m.M_PRICES)]},
                "workspace/symbol": [{"name": "Пересчитать", "location": at("Цены", 10)}], "textDocument/foldingRange": [{"startLine": a, "endLine": b} for a, b in ((0, 22), (2, 9), (10, 12), (15, 17), (19, 20))], "textDocument/semanticTokens/full": {"data": [0, 0, 8, 7, 0, 2, 0, 22, 6, 0]}}

        def failed(change: Any = None, key: str = "") -> list[str]:
            answers = copy.deepcopy(good)
            if change:
                change(answers[key])
            lab, s = Lab(None, []), mock.MagicMock(gone=False, late=0, broken="")
            s.ask.side_effect = lambda method, *_: answers.get(method)
            s.proc.poll.return_value, s.proc.wait.return_value = None, 0
            with tempfile.TemporaryDirectory() as ws, mock.patch.object(lsp, "Lsp", return_value=s), mock.patch.object(lsp.time, "sleep"), mock.patch.object(lsp.stands, "project", return_value=Path(ws)):
                (Path(ws) / "home_lsp").mkdir()
                (Path(ws) / "home_lsp" / "lsp.txt").write_text("", encoding="utf-8")
                lsp.run(lab, Path("app"), Path(ws))
            return [c["id"] for c in lab.checks if c["status"] != "pass"]
        self.assertEqual(failed(), [])
        for key, extra in (("definition", at("Запуск", 1)), ("references", at("Цены", 10)), ("documentSymbol", {"name": "Чужой"}), ("foldingRange", {"startLine": 1, "endLine": 3})):
            for what, change in {"лишняя": lambda r: r.append(extra), "повтор": lambda r: r.append(r[0])}.items():
                with self.subTest(key, what=what):
                    self.assertEqual(failed(change, f"textDocument/{key}"), [f"lsp.{key}"])
        for row in ({"label": "Чужой"}, {"label": "Курс"}, {"label": ""}):
            self.assertEqual(failed(lambda r: r["items"].append(row), "textDocument/completion"), ["lsp.completion"], row)
        self.assertEqual(failed(lambda r: r.append({"name": "Пересчитать", "location": at("Запуск", 1)}), "workspace/symbol"), ["lsp.workspaceSymbol"])
        self.assertEqual(failed(lambda r: r["data"].extend([90, 0, 5, 0, 0]), "textDocument/semanticTokens/full"), ["lsp.semanticTokens"])


class Contract(unittest.TestCase):
    """Обещания из tools/list. Верный ответ и верная схема замечаний не дают, а каждая порча видна."""

    SCHEMA = {"type": "object", "properties": {"action": {"enum": ["a", "b"]}, "limit": {"type": ["integer", "null"], "minimum": 0, "default": None}, "at": {"$ref": "#/$defs/At"}}, "required": ["action"],
              "oneOf": [{"properties": {"action": {"const": "a"}}, "required": ["limit"]}, {"required": ["at"]}], "$defs": {"At": {"type": "object", "properties": {"line": {"type": "integer"}}, "required": ["line"], "additionalProperties": False}}}

    def lab(self, tool: str, schema: dict, *answers: tuple) -> Lab:
        """answers: (вид, текст, structuredContent)."""
        lab = Lab(None, [])
        lab.tools = {"dump": {tool: schema}}
        lab.calls = {str(n): Answer("dump", tool, {}, {"kind": kind, "text": text, "sc": sc, "ms": 1}, []) for n, (kind, text, sc) in enumerate(answers)}
        contract.promises(lab)
        return lab

    def test_schema(self) -> None:
        def flaws(**more: Any) -> bool:
            lab = self.lab("outline", {"inputSchema": {**self.SCHEMA, **more}, "outputSchema": self.SCHEMA})
            return {c["id"]: c["status"] for c in lab.checks}["outline.schema"] == "fail"
        props = self.SCHEMA["properties"]
        self.assertFalse(flaws())
        for more in ({"required": ["action", "нет"]}, {"properties": {**props, "x": {"type": "int"}}}, {"properties": {**props, "x": {"$ref": "#/$defs/Нет"}}}, {"properties": {**props, "x": {"enum": []}}},
                     {"properties": {**props, "x": {"type": "integer", "default": "1"}}}, {"oneOf": [{"properties": {"y": {}}, "required": ["нет"]}]}, {"properties": {**props, "x": {"type": "array", "items": {"type": "строка"}}}}):
            with self.subTest(more):
                self.assertTrue(flaws(**more))
        self.assertTrue(flaws(properties={**props, "x": {"type": "object", "required": ["line"]}}), "описание полей пропало у вложенного объекта")
        base = {"type": "object", "properties": {"line": {"type": "integer"}}}
        for good in ({**base, "properties": {**base["properties"], "sub": {"type": "array", "items": {"$ref": "#"}}}}, {**base, "properties": {**base["properties"], "end": {"$ref": "#/properties/line"}}},
                     {"type": "object", "properties": {"at": {"$ref": "#/definitions/At"}}, "definitions": {"At": base}}, {"properties": {}, "$ref": "#/$defs/At", "required": ["line"], "$defs": {"At": base}},
                     {"properties": {}, "allOf": [base], "required": ["line"]}, {"type": "object", "oneOf": [base, base], "required": ["line"]}, {"type": "object", "patternProperties": {"^l": {"type": "integer"}}, "required": ["line"]}):
            with self.subTest(good):
                self.assertEqual(contract.flaws(good, good, ""), [])

    def test_words_of_the_schema(self) -> None:
        """Слово схемы, верное значение, неверное."""
        line = {"type": "integer"}
        for s, good, wrong in (({"properties": {"sub": {"items": {"$ref": "#"}}, "n": line}}, {"sub": [{"n": 1}]}, {"sub": [{"n": "1"}]}), ({"patternProperties": {"^[0-9]+$": line}, "additionalProperties": False}, {"7": 1}, {"7": "1"}),
                               ({"patternProperties": {"^[0-9]+$": line}, "additionalProperties": False}, {}, {"имя": 1}), ({"prefixItems": [line, {"type": "string"}], "items": False}, [1, "а"], [1, "а", 2]), (line, 1.0, 1.5),
                               ({"not": {"required": ["state"]}}, {}, {"state": 1}), ({"oneOf": [{"required": ["a"]}, {"required": ["b"]}]}, {"a": 1}, {"a": 1, "b": 1}), ({"dependentRequired": {"a": ["b"]}}, {"b": 1}, {"a": 1}),
                               ({"minItems": 1}, [0], []), ({"maxLength": 2}, "аб", "абв"), ({"exclusiveMinimum": 0}, 1, 0)):
            with self.subTest(s):
                self.assertEqual([bool(contract.misfit(x, s, s)) for x in (good, wrong)], [False, True])
        for s in ({"not": {"pattern": "^а"}}, {"oneOf": [{"pattern": "^а"}, {"pattern": "^б"}]}, {"patternProperties": {"(": line}, "additionalProperties": False}):
            self.assertEqual(contract.misfit({"б": 1} if "patternProperties" in s else "б", s, s), [], "чего сканер не понимает, того сбоем не называет")

    def test_answer_fits_the_schema(self) -> None:
        def bad(sc: Any, kind: str = "ok", schema: Any = self.SCHEMA) -> bool:
            lab = self.lab("outline", {"inputSchema": {}, **({"outputSchema": schema} if schema else {})}, ("ok", "", {"action": "a", "limit": 1}), (kind, "", sc))
            return {c["id"]: c["status"] for c in lab.checks}["outline.output"] == "fail"
        for sc in ({"action": "a", "limit": 0}, {"action": "b", "at": {"line": 1}}, {"action": "a", "limit": None, "новое": 1}):
            self.assertFalse(bad(sc), sc)
        for sc in (None, {"limit": 1}, {"action": "c", "at": {"line": 1}}, {"action": "a", "limit": "1"}, {"action": "a", "limit": True}, {"action": "a", "limit": -1}, {"action": "a"}, {"action": "b", "at": {"line": 1, "col": 2}}, {"action": "b", "at": {"line": "1"}}):
            self.assertTrue(bad(sc), sc)
        self.assertEqual([bad(None, kind="refusal"), bad(None, schema=None)], [False, False], "отказ и инструмент без outputSchema ничего не обещают")
        lab = self.lab("outline", {"outputSchema": self.SCHEMA})
        lab.calls, lab.checks = {"1": Answer("ext", "outline", {}, {"kind": "ok", "text": "", "sc": {"limit": 1}, "ms": 1}, [])}, []
        contract.promises(lab)
        self.assertEqual({c["id"]: c["status"] for c in lab.checks}["outline.output"], "fail", "программа на всех стендах одна, и схема тоже")

    def test_insides_are_not_shown(self) -> None:
        shown = lambda text, kind="refusal": {c["id"]: c["status"] for c in self.lab("outline", {}, (kind, text, None)).checks}["refusal.trace"] == "fail"  # noqa: E731
        for text in ("thread 'main' panicked at crates/mcp/src/lib.rs:10:5", "called `Option::unwrap()` on a `None` value", "ошибка в crates\\mcp\\src\\lib.rs:120", "нет доступа: crates/mcp-server/src/lib.rs", "stack backtrace:\n 0: rust_begin_unwind"):
            self.assertTrue(shown(text) and shown(text, "ok"), text)
        for text in ("budget_too_small: minimum_output_tokens 418", "нет файла CommonModules/Цены/Ext/Module.bsl:12", "Паника = Истина; // thread main", "нет такого правила: panic", "справка: https://docs.rs/regex/"):
            self.assertFalse(shown(text), text)

    def test_least_numbers(self) -> None:
        """limit = 0: отказ или пусто, но не «без предела». Меньше minimum: только отказ, пока minimum объявлен."""
        def red(answer: Any, low: int | None = 0, unit: str = "search search_code", p: str = "limit") -> list[str]:
            lab = Lab(None, [])
            lab.schema = {unit: {"params": {p: {"type": "integer", **({"minimum": low} if low is not None else {})}, "query": {"type": "string"}}, "required": []}}
            lab.call = lambda stand, unit, args: Answer(stand, unit, args, dict(zip(("kind", "text", "sc", "ms"), (*answer(args.get(p, 10)), None, 1))), [])  # type: ignore[method-assign]
            contract.numbers(lab)
            self.assertEqual(len(lab.checks), 2)
            return [c["id"].split(".")[-1] for c in lab.checks if c["status"] == "fail"]
        rows_ = lambda n: ("ok", "строка\n" * n)  # noqa: E731
        refuse = ("refusal", "limit")
        self.assertEqual(red(lambda n: refuse if n < 0 else rows_(n)), [])
        self.assertEqual(red(lambda n: refuse if n < 1 else rows_(n)), [])
        self.assertEqual(red(lambda n: refuse if n < 1 else rows_(n), low=1), [])
        self.assertEqual(red(lambda n: refuse if n < 0 else rows_(n or 10)), ["least"], "ноль понят как «по умолчанию»")
        self.assertEqual(red(lambda n: rows_(max(n, 0))), ["below"], "отрицательное принято молча")
        self.assertEqual(red(lambda n: rows_(max(n, 0)), low=None), [], "minimum не объявлен, и отказ не обещан")
        self.assertEqual(red(lambda n: refuse if n < 0 else rows_(n) if n else ("ok", "Просмотрено 0 строк: предел limit = 0. " + "Увеличьте его. " * 9)), [], "пояснение длиннее ответа, но это не строки")
        new = lambda n: refuse if n < 0 else rows_(n or 10)  # noqa: E731
        long = lambda n: refuse if n < 0 else ("ok", "Код\n" + "а" * (n * 100 or 5000))  # noqa: E731
        self.assertEqual(red(long), ["least"], "записей столько же, а текст весь")
        self.assertEqual(red(lambda n: refuse if n < 0 else ("ok", "а\nб\n-- ответ усечён по limit" if n == 2 else "а\nб\nв\n")), ["least"], "подмена нуля даже если ответ с пределом длиннее")
        self.assertEqual(red(lambda n: refuse if n < 0 else ("ok", "а\nб\n-- ответ усечён по limit\n" if n == 2 else "а\nб\nв")), ["least"], "пометка с завершающим LF не скрывает подмену нуля")
        self.assertEqual(red(lambda n: refuse if n < 0 else ("refusal", "budget_too_small") if n == 2 else ("ok", "а\nб\nв\n")), ["least"], "подмена нуля когда малый предел отклонён")
        self.assertEqual(red(lambda n: refuse if n < 0 else ("refusal", "budget_too_small") if n == 900 else rows_(3 if n == 0 else 10), p="max_output_tokens"), ["least"], "малый бюджет отклонён, а ноль вернул записи")
        self.assertEqual(red(lambda n: refuse if n < 1 else rows_(1 if n == 10 else n), low=1, unit="graph neighbors", p="depth"), [], "depth=1 совпадает с default и меньше depth=2")
        one_node = Answer("dump", "graph neighbors", {}, {"kind": "ok", "text": "", "sc": {"result": {"nodes": [{"id": "m"}], "total": 1}}, "ms": 1}, [])
        two_nodes = Answer("dump", "graph neighbors", {}, {"kind": "ok", "text": "", "sc": {"result": {"nodes": [{"id": "m"}, {"id": "n"}], "total": 2}}, "ms": 1}, [])
        self.assertFalse(contract.exceeds(one_node, two_nodes, one_node), "depth=0 -> 1 узел меньше depth=2 -> 2 узла")
        note_empty = Answer("dump", "diagnostics file", {}, {"kind": "ok", "text": "", "sc": {"findings": [], "reasons": ["result_cap"], "hints": ["raise limit"]}, "ms": 1}, [])
        one_big = Answer("dump", "diagnostics file", {}, {"kind": "ok", "text": "", "sc": {"findings": [{"message": "x" * 200}]}, "ms": 1}, [])
        refused_budget = Answer("dump", "diagnostics file", {}, {"kind": "refusal", "text": "budget_too_small", "sc": None, "ms": 1}, [])
        self.assertFalse(contract.exceeds(note_empty, one_big, one_big), "служебные пояснения не считаются выданными записями")
        self.assertFalse(contract.exceeds(note_empty, refused_budget, one_big), "пояснения не считаются записями и при отказе по бюджету")
        one_big_hints = Answer("dump", "diagnostics file", {}, {"kind": "ok", "text": "", "sc": {"findings": [{"message": "x" * 200}], "hints": []}, "ms": 1}, [])
        self.assertFalse(contract.exceeds(note_empty, refused_budget, one_big_hints), "пустой hints в эталоне не делает hints данными")
        hit = lambda sc: Answer("dump", "search search_code", {}, {"kind": "ok", "text": "", "sc": sc, "ms": 1}, [])  # noqa: E731
        self.assertTrue(contract.exceeds(hit({"hits": [{"id": "m"}]}), refused_budget, hit({"status": "not_ready"})), "not_ready эталон не прячет выдачу при отказе по бюджету")
        refused_json = Answer("dump", "search search_code", {}, {"kind": "refusal", "text": '{"reason":"budget_too_small"}', "sc": None, "ms": 1}, [])
        self.assertTrue(contract.exceeds(hit({"hits": [{"id": "m"}]}), refused_json, hit({"status": "not_ready"})), "JSON отказа по бюджету не служит эталоном полей")
        full_hits = hit({"hits": [{"id": "m"}, {"id": "n"}]})
        self.assertTrue(contract.exceeds(full_hits, hit({}), full_hits), "пустой b.data не прячет structuredContent")
        self.assertFalse(contract.exceeds(hit({"hits": []}), hit({}), full_hits), "пустые данные при пустом b.data не рост")
        refs_ = lambda *xs: hit({"references": list(xs)})  # noqa: E731
        self.assertTrue(contract.exceeds(refs_({"snippet": "Пересчитать"}), refs_({"snippet": "Пер", "snippet_truncated": True}), refs_({"snippet": "Пересчитать"}, {"snippet": "Курс"})), "служебные поля внутри списков тоже очищаются")
        mk_info = lambda text, sc: Answer("dump", "metadata info", {}, {"kind": "ok", "text": text, "sc": sc, "ms": 1}, [])  # noqa: E731
        info_full = mk_info("# Конфигурация: C\n- UUID: 123\n- Всего объектов метаданных: 5\n- Общие модули: 2", {"source": "source", "configuration": {"name": "C", "total_objects": 5, "extensions": []}, "truncated": False})
        info_small = mk_info("# Конфигурация: C\n-- усечено под max_output_tokens --", None)
        self.assertTrue(contract.exceeds(info_full, info_small, info_full), "подмена нуля обычной сводкой видна и когда b потерял structuredContent")
        self.assertFalse(contract.exceeds(mk_info("Ответ усечён по max_output_tokens=0", {"truncated": True}), mk_info("Ответ усечён по max_output_tokens=60", None), info_full), "служебный structuredContent не раздувает размер текста")
        mk_exec = lambda sc: Answer("live", "execute run", {}, {"kind": "ok", "text": "", "sc": sc, "ms": 1}, [])  # noqa: E731
        floor = {"success": True, "truncated": True}
        self.assertTrue(contract.exceeds(mk_exec({**floor, "messages": [{"text": "Первое"}]}), mk_exec(floor), mk_exec({"success": True, "truncated": False, "messages": [{"text": "Первое"}, {"text": "Второе"}]})))
        self.assertTrue(contract.exceeds(mk_exec({**floor, "messages": [{"text": "Первое"}]}), mk_exec({**floor, "messages": [{"text": "Пер"}]}), mk_exec({"success": True, "messages": [{"text": "Первое"}, {"text": "Второе"}]})))
        self.assertEqual(red(lambda n: refuse if n < 1 else ("ok", f"Кресло\nВремя: {2 if n == 2 else 1} мс"), low=1), [], "время не считается ростом выдачи")
        mk_txt = lambda t: Answer("dump", "search search_code", {}, {"kind": "ok", "text": t, "sc": None, "ms": 1}, [])  # noqa: E731
        self.assertFalse(contract.exceeds(mk_txt("Просмотрено 0 строк: предел limit = 0. Увеличьте его."), mk_txt(""), mk_txt("")), "одна строка-пояснение над пустым не рост")
        self.assertEqual([red(new, unit="symbol_info", p="max_usages"), red(lambda n: refuse if n < 0 else rows_(n), unit="symbol_info", p="max_usages")], [["least"], []], "предела в EFFECTS ещё нет")
        self.assertTrue(contract.misfit({"valid": 1}, {"properties": {"valid": {"const": True}}}, {}))
        self.assertEqual(contract.misfit(True, {"oneOf": [{"const": True}, {"const": 1}]}, {}), [])
        anchor = {"type": "object", "$defs": {"S": {"$anchor": "text", "type": "string"}}, "not": {"$ref": "#text"}}
        self.assertEqual(contract.misfit({}, anchor, anchor), [])
        lab_neg = Lab(None, [])
        lab_neg.stands["dump"] = mock.Mock(alive=True, call=lambda tool, args: {"kind": "protocol", "text": "panicked at crates/mcp/src/lib.rs:10:5" if tool == "нет_такого_инструмента" else "action " + " ".join(checks.ACTIONS[tool]), "sc": None, "ms": 1})  # type: ignore[assignment]
        checks.negative(lab_neg)
        contract.promises(lab_neg)
        self.assertEqual({c["id"]: c["status"] for c in lab_neg.checks}["refusal.trace"], "fail")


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
        self.assertEqual(fields({"forms": ["a"], "rows": [{"a": 1}, {"b": {"c": None}}], "Имя склада": 1}), {"forms", "forms[]", "rows", "rows[]", "rows[].a", "rows[].b", "rows[].b.c (пусто)", "*"})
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
        for head in ("Справочник.Склады", "CatalogManager.&lt;Catalog name&gt;.НайтиПоКоду / FindByCode"):
            self.assertIn("раздел «*»", self.shape(f"## {head}\n- Продажи"))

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

    def test_fuller_answer_is_not_a_loss(self) -> None:
        """Пропали пометка о нехватке, ход индексации или поле, всегда пустое, - не потеря. Пропали данные рядом - потеря."""
        def lost(was: dict, now: dict) -> list[str]:
            old, new = ({"answers": {"t {}": {"tool": "t", "fields": sorted(fields(x))}}} for x in (was, now))
            return [f["field"] for f in report.lost_fields(old, new)]
        data = {"name": "a", "error": "b", "total": 0, "found": False, "progress_by_file": 1, "counts": {"hint": 1}, "completeness": "a", "errors": 1, "codes": ["a"], "string_resolved": 1}
        for mark in ({"reasons": [{"code": "a", "path": "b"}]}, {"reason_code": "a"}, {"dropped": ["a"]}, {"dropped_count": 1}, {"previews_omitted": 6}, {"truncated": True}, {"resolution_incomplete": True}, {"location_unavailable": "a"},
                     {"predefined_unread": True}, {"unsupported_paths": ["a"]}, {"degraded": "a"}, {"stale": False}, {"metadata_issues_total": 1}, {"budget_exhausted": True}, {"budget_hint": "a"},
                     {"progress": {"total": 3}}, {"picture": None}, {"picture": ""}, {"picture": []}, {"picture": {}}):
            with self.subTest(mark):
                self.assertEqual(lost({**data, **mark}, data), [])
                self.assertEqual(lost({**data, **mark}, mark), sorted(data))
        self.assertEqual(lost({"counts": {"hint": 1, "error": 1}}, {"counts": {"error": 1}}), ["counts.hint"])
        links = {"by_provenance": {"resolved": 1, "inferred": 1}}
        self.assertEqual([lost(links, {"by_provenance": {x: 2}}) for x in links["by_provenance"]], [[], ["by_provenance.resolved"]], "неточные связи стали точными")
        self.assertEqual(lost({"providers": [{"state": "a"}]}, {"providers": []}), ["providers[]"])
        self.assertEqual(lost({"location": {"root_id": "", "path": "a"}}, {"location": {"path": "a"}}), ["location.root_id"], "пустой root_id - корень базовой конфигурации")

    def test_emptied_value_is_lost(self) -> None:
        """Поле на месте, а значения в нём больше нет ни в одном ответе. Пустое только в части ответов и пустое из-за индексации - не потеря."""
        def lost(was: list, now: list) -> list[str]:
            old, new = ({"answers": {str(i): {"tool": "t", "fields": sorted(fields(x))} for i, x in enumerate(xs)}} for xs in (was, now))
            return [f["field"] for f in report.lost_fields(old, new)]
        for empty in (None, "", {}):
            self.assertEqual(lost([{"picture": "a", "rows": [{"id": 1, "name": "a"}]}], [{"picture": empty, "rows": [{"id": 1, "name": empty}]}]), ["picture", "rows[].name"])
        self.assertEqual(lost([{"picture": "a"}] * 2, [{"picture": None}, {"picture": "b", "new": None}]), [])
        self.assertEqual(lost([{"found": True, "total": 3}], [{"found": False, "total": 0}]), [], "ложь и ноль - тоже ответ")
        self.assertEqual(lost([{"freshness": {"revision": "a"}, "name": "a"}], [{"freshness": {"revision": None}, "name": None}]), ["name"])
        self.assertEqual([lost([{"root_id": ""}], [{"root_id": x}]) for x in ("", None)], [[], ["root_id"]])


class HonestAnswers(unittest.TestCase):
    """Верный ответ новой версии проверку проходит, а настоящая потеря рядом - нет."""

    def answer(self, sc: dict, tool: str = "t") -> Answer:
        return Answer("dump", tool, {}, {"kind": "ok", "text": "", "sc": sc, "ms": 1}, [])

    def test_effects(self) -> None:
        full, found = {"outcome": "resolved", "total": 5, "total_is_lower_bound": False}, lambda *cs: {"result": {"findings": [{"code": c} for c in cs]}}
        partial, rows_ = {**full, "outcome": "partial", "total_is_lower_bound": True}, {"rows": ["а"] * 50}
        for tool, param, a, b, want in (
            ("references", "max_files", {**partial, "total": 2}, partial, True), ("references", "max_files", {**partial, "total": 2}, full, True), ("references", "max_files", {**partial, "total": 2}, {"total": 5}, True), ("references", "max_files", {**partial, "total": None}, full, True),
            ("references", "max_files", partial, partial, False), ("references", "max_files", {**full, "total": 2}, full, False),
            ("references", "anchor_root_id", {"outcome": "not_found"}, partial, True), ("references", "anchor_root_id", {"outcome": "not_found"}, full, True), ("references", "anchor_root_id", partial, partial, False),
            ("references", "anchor_root_id", {"outcome": "not_found"}, {"outcome": "not_found"}, False),
            ("diagnostics snippet", "code", found("SelfAssign", "New"), found(), True), ("diagnostics snippet", "code", found("New"), found(), False),
            ("outline", "max_output_tokens", {"completeness": {"reasons": [{"code": "output_budget"}]}}, rows_, True), ("references", "max_output_tokens", {"previews_omitted": 6}, rows_, True), ("outline", "max_output_tokens", {"rows": ["а"]}, rows_, False),
            ("outline", "max_output_tokens", {"rows": ["а"], "truncated": False, "budget_exhausted": False, "budget_hint": None, "omitted": 0, "completeness": {"status": "complete", "reasons": []}}, rows_, False),
            ("outline", "max_output_tokens", {"rows": ["а"], "truncated": True}, rows_, True),
        ):
            with self.subTest(tool, param=param, a=a):
                e = next(e for e in EFFECTS if (e.tool, e.param) == (tool, param))
                self.assertEqual(bool(e.test(self.answer(a), self.answer(b))), want)
        self.assertEqual([self.answer({"outcome": x}).soft for x in ("partial", "not_found")], ["", "not_found"])

    def test_two_servers(self) -> None:
        """Волатильных полей времени сверка не видит, а разницу в полезных данных видит."""
        make = lambda n, **own: index_checks.norm(self.answer({"query_ms": n, "result": {"duration_ms": n, "total": 1, "nodes": [{"id": "a"}], **own}, "freshness": {"queued_ms": n, "completeness": {"status": "complete"}}}))  # noqa: E731
        self.assertEqual(make(1), make(2))
        for own in ({"total": 2}, {"nodes": [{"id": "b"}]}, {"nodes": []}, {"findings": [{"code": "SelfAssign"}], "counts": {"error": 1}}, {"categories": {"Документ": 2}}):
            self.assertNotEqual(make(1), make(1, **own))
        self.assertNotEqual(index_checks.norm(self.answer({"freshness": {"completeness": {"status": "complete"}}})), index_checks.norm(self.answer({"freshness": {"completeness": {"status": "partial"}}})))

    def test_known_variables(self) -> None:
        """Параметр снимает находку о переменной, а находку в соседней строке оставляет. Новое правило, которое срабатывает в обоих ответах, не мешает."""
        e = next(e for e in EFFECTS if (e.tool, e.param) == ("diagnostics snippet", "known_variables"))
        found = lambda *places: self.answer({"result": {"findings": [{"code": c, "range": {"start_line": n}} for c, n in places]}})  # noqa: E731
        self_, unknown, new = ("SelfAssign", 0), ("UnknownVariable", 1), (("New", 0), ("New", 1))
        for a, b, want in (((self_,), (self_, unknown), True), ((self_, *new), (self_, unknown, *new), True), ((self_, unknown), (self_, unknown), False), ((), (self_, unknown), False), (new, (self_, unknown, *new), False), ((), (unknown,), False)):
            self.assertEqual(bool(e.test(found(*a), found(*b))), want, (a, b))

    def test_log_is_cut(self) -> None:
        """Пометка об усечении журнала может называться иначе, но быть она должна."""
        e = next(e for e in EFFECTS if (e.tool, e.param) == ("event_log", "max_output_tokens"))
        log = lambda n, **more: self.answer({"columns": ["Дата"], "rows": [["а"]] * n, "returned": n, "total": 3, "truncated": False, **more})  # noqa: E731
        for mark in ({"budget_exhausted": True}, {"truncated": True}, {"omitted": 1}, {"completeness": {"reasons": [{"code": "output_budget"}]}}):
            self.assertEqual([bool(e.test(log(n, **mark), log(3))) for n in (2, 3)], [True, False], mark)
        self.assertFalse(e.test(log(2), log(3)), "о пропаже записей не сказано")
        self.assertFalse(e.test(log(2, elapsed_ms=1), log(3, elapsed_ms=2)), "изменение времени не пометка об усечении")
        self.assertFalse(e.test(self.answer({"columns": ["Комментарий"], "rows": [["connection truncated"], ["b"]], "returned": 2, "total": 3, "truncated": False}), self.answer({"columns": ["Комментарий"], "rows": [["connection truncated"], ["b"], ["c"]], "returned": 3, "total": 3, "truncated": False})), "слово в ячейке не пометка об усечении")
        refused = Answer("live", "event_log", {}, {"kind": "refusal", "text": "budget_too_small", "sc": None, "ms": 1}, [])
        self.assertTrue(e.allow_refusal and e.test(refused, log(3)))

    def test_module_in_old_encoding(self) -> None:
        """Модуль в cp1251 не прочитан, и об этом сказано, либо прочитан, и тогда ответ - о нём самом."""
        why, read, empty = {"completeness": {"reasons": [{"code": "unreadable_files"}]}}, {"symbol": "МетодВ1251", "findings": []}, {"total": 0}
        for outline, other, want in ((why, why, {"pass"}), (read, read, {"pass"}), (read, why, {"pass"}), (read, empty, {"fail"}), (empty, read, {"fail"}), (read, {**read, "error": "not_found"}, {"fail"})):
            lab = Lab(None, [])
            lab.schema = {}
            lab.call = lambda s, u, args, outline=outline, other=other, **_: Answer(s, u, args, {"kind": "ok", "text": json.dumps(x := outline if u == "outline" else other, ensure_ascii=False), "sc": x, "ms": 1}, [])  # type: ignore[method-assign]
            checks.odd(lab)
            self.assertEqual({c["status"] for c in lab.checks if c["id"].startswith("layout.cp1251.") and c["id"] != "layout.cp1251.outline"}, want, (outline, other))

    def test_snippet_is_isolated(self) -> None:
        for more, status in (0, "pass"), (1, "fail"):
            lab, n = Lab(None, []), iter(range(999))
            lab.call = lambda s, u, args, n=n, more=more, **_: self.answer({"result": {"new": (i := next(n)), "counts": {}, "findings": [{"code": "R", "range": {"start_line": i * more}}]}}, u)  # type: ignore[method-assign]
            checks.snippets(lab)
            self.assertEqual({c["id"]: c["status"] for c in lab.checks}["snippet.isolated"], status)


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

    def test_calls_at_once(self) -> None:
        """Программа отвечает на пачку в обратном порядке. Верная - каждому своё, испорченная - всем ответ на последний вопрос или только первому."""
        body = ("import queue, threading\nbox = queue.Queue()\ndef read():\n    for line in sys.stdin: box.put(json.loads(line))\n    box.put(None)\nthreading.Thread(target=read, daemon=True).start()\n"
                "while (m := box.get()):\n    time.sleep(0.1); some = [m]\n    while not box.empty(): some.append(box.get())\n    some = [x for x in some if x and 'id' in x]\n"
                "    for x in PICK:\n        print(json.dumps({'id': x['id'], 'result': {'content': [{'text': json.dumps({'status': 'ok', 'name': (WHOSE).get('params', {}).get('arguments')})}]}}), flush=True)\n")
        for pick, whose, want in (("some[::-1]", "x", "pass"), ("some[::-1]", "some[-1]", "fail"), ("some[:1]", "x", "fail")):
            lab, burst = Lab(None, []), Server.burst
            with self.subTest(pick + whose), mock.patch.object(Server, "burst", lambda sv, calls: burst(sv, calls, 2)):
                with lab.start("dump", Path(sys.executable), self.program(body.replace("PICK", pick).replace("WHOSE", whose)), self.ws / f"{len(pick)}{whose[:4]}"):
                    for n in range(3):
                        lab.call("dump", "outline", {"path": str(n)})
                    contract.parallel(lab)
                self.assertEqual([(c["id"], c["status"]) for c in lab.checks], [("outline.parallel", want)])

    def test_what_differs_among_calls(self) -> None:
        """Время, поле «ждал очереди» и просьба повторить - не расхождение. Другая строка - расхождение."""
        def verdict(alone: tuple, many: tuple) -> str:
            lab = Lab(None, [])
            raw = lambda x: dict(zip(("kind", "text", "sc", "ms"), (*x, 1)))  # noqa: E731
            lab.stands = {"dump": mock.Mock(burst=lambda calls: [raw(many)] * len(calls), call=lambda tool, args: raw(alone))}  # type: ignore[dict-item]
            lab.calls = {"1": Answer("dump", "outline", {}, raw(alone), [])}
            contract.parallel(lab)
            return lab.checks[0]["status"]
        table = lambda ms, row="Кресло": ("ok", f"## Результат\n- {row}\n\nВремя: {ms} мс", None)  # noqa: E731
        fine = ("ok", "{}", {"status": "ok", "name": "а"})
        for text in ("Время (мс): {}", "за {} секунды", "{} 234 мс", "took {} min"):
            self.assertEqual(verdict(("ok", text.format(1), None), ("ok", text.format(27), None)), "pass", text)
        for alone, many, want in ((table(1), table(27), "pass"), (table(1), table(1, "Стол"), "fail"), (fine, ("ok", "{}", {**fine[2], "queued_ms": 7}), "pass"), (fine, ("ok", "{}", {"status": "ok"}), "fail"),
                                  (("ok", "{}", {"result": {"findings": [{"code": "A"}], "counts": {"error": 1}}}), ("ok", "{}", {"result": {"findings": [], "counts": {"error": 0}}}), "fail"),
                                  (("ok", "{}", {"stale": False, "reload": "none", "result": {"nodes": []}}), ("ok", "{}", {"stale": False, "result": {"nodes": []}}), "fail"),
                                  (("ok", "", {"columns": ["ИмяПользователя", "Событие"], "rows": [["Кассир", "Обмен.Ошибка"]], "returned": 1, "total": 1}), ("ok", "", {"columns": ["ИмяПользователя", "Событие"], "rows": [["Обмен.Ошибка", "Кассир"]], "returned": 1, "total": 1}), "fail"),
                                  (fine, ("ok", "{}", {"status": "not_ready", "retry_after_ms": 1500}), "pass"), (table(1), ("refusal", "Сервер занят, повторите", None), "pass"), (table(1), ("refusal", "нет такого файла", None), "fail")):
            with self.subTest(many):
                self.assertEqual(verdict(alone, many), want)

    def test_child_lab_seen_propagates(self) -> None:
        lab = Lab(None, [])
        x = lab.child()
        x.locks["dump"] = lab.lock
        x.stands["dump"] = mock.Mock(alive=True, late=0, closed=False)  # type: ignore[assignment]
        x.stands["dump"].tail.return_value = ""
        x.stands["dump"].call.side_effect = [{"kind": k, "text": t, "sc": None, "ms": 1} for k, t in (("refusal", "panicked at src/lib.rs:4"), ("timeout", "timeout"), ("ok", "ok"))]
        for _ in range(3):
            x.call("dump", "graph status", {}, again=True)
        x.close()
        x.close()
        self.assertEqual(len(lab.seen), 3, "повторный close() не дублирует записи в seen")
        contract.promises(lab)
        index_checks.protocol(lab)
        st = {c["id"]: c["status"] for c in lab.checks}
        self.assertEqual((st["refusal.trace"], st["server.timeouts"]), ("fail", "fail"))

    def test_hung_server_in_parallel_is_stopped(self) -> None:
        lab = Lab(None, [])
        burst, call = Server.burst, Server.call
        with mock.patch.object(Server, "burst", lambda sv, calls: burst(sv, calls, 0.15)), mock.patch.object(Server, "call", lambda sv, tool, args=None: call(sv, tool, args, 0.15)):
            with lab.start("dump", Path(sys.executable), self.program(self.ANSWER), self.ws / "hang_par") as sv:
                lab.calls["a"] = Answer("dump", "outline", {"path": "x"}, {"kind": "ok", "text": "x", "sc": None, "ms": 1}, [])
                contract.parallel(lab)
                sv.proc.wait(5)
                index_checks.protocol(lab)
                self.assertGreaterEqual(sv.late, 2)
        st = {c["id"]: c["status"] for c in lab.checks}
        self.assertEqual((st["outline.parallel"], st["server.timeouts"], st["server.alive"]), ("fail", "fail", "fail"))

    def test_server_died_among_calls(self) -> None:
        with Server(Path(sys.executable), self.program(self.ANSWER + "    else: sys.exit(3)\n"), self.ws / "home") as sv:
            sv.proc.stdin.flush()
            self.assertEqual({x["kind"] for x in sv.burst([("t", {})] * 3, 20)}, {"dead"})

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
        with mock.patch.object(Server, "until", float("inf")), mock.patch.object(Server, "cancelled", False):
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
        row = '{"ruleId": "SelfAssign", "locations": [{"physicalLocation": {"artifactLocation": {"uri": "src/cf/А.bsl"}, "region": {"startLine": 3}}}]}'
        file, case = '{"file": "src\\\\cf\\\\А.bsl", "issues": 1}', '<testcase classname="src/cf/А.bsl" name="SelfAssign [3:1] текст"/>'
        for fmt, one, full, empty in (("sarif", row, '{"runs": [{"results": [%s]}]}', '{"runs": [{"results": []}]}'), ("json", file, '{"diagnostics": [%s]}', '{"diagnostics": []}'),
                                      ("junit", case, '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1"><testsuite tests="1">%s</testsuite></testsuites>', '<testsuites tests="0"/>')):
            want, comma = "А.bsl" if fmt == "json" else ("А.bsl", "SelfAssign", 2), "" if fmt == "junit" else ", "
            self.assertEqual([rules.listed(fmt, t) for t in (full % one, empty, "")], [{want: 1}, {}, {}], fmt)
            self.assertNotEqual(rules.listed(fmt, full % (one + comma + one)), {want: 1}, f"{fmt}: повтор")
        self.assertEqual(rules.listed("junit", '<testsuites tests="2"><testsuite tests="1">%s</testsuite></testsuites>' % case), {}, "неверное число")

    def test_version_is_checked(self) -> None:
        for out, want in ((dict(stdout="bsl-analyzer version 1.2.3\n", stderr="", returncode=0), "pass"), (dict(stdout="", stderr="panicked", returncode=101), "fail"), (dict(stdout="", stderr="", returncode=0), "fail")):
            with self.subTest(want), mock.patch.object(release.subprocess, "run", return_value=mock.Mock(**out)), mock.patch.object(scan.stands, "build", side_effect=OSError), mock.patch("builtins.print"):
                self.assertEqual({c["id"]: c["status"] for c in scan.scan(Path("app"), None, "1.2.3", False)["checks"]}["cli.version"], want)

    def test_answer_is_kept_whoever_asked_first(self) -> None:
        """Поля помним у каждого удачного ответа, а текст - у опорного вызова, даже если первой тот же вызов сделала проверка, которой текст не нужен."""
        lab, sv = Lab(None, []), mock.Mock()
        sv.call.return_value = {"kind": "ok", "text": "{}", "sc": {"rows": [1]}, "ms": 0}
        lab.stands["dump"], lab.locks["dump"] = sv, threading.Lock()
        lab.call("dump", "outline", {})
        said = lambda: [(a["fields"], "answer" in a) for a in lab.snap.values()]  # noqa: E731
        self.assertEqual(said(), [(["rows", "rows[]"], False)])
        lab.call("dump", "outline", {}, keep=True)
        self.assertEqual(said(), [(["rows", "rows[]"], True)])
        self.assertEqual(sv.call.call_count, 1)
        lab.call("dump", "outline", {}, again=True)
        self.assertEqual(said(), [(["rows", "rows[]"], True)], "повтор опорного вызова не стирает")
        lab.snap.clear()
        for kind, want in (("refusal", []), ("ok", [(["rows", "rows[]"], False)]), ("refusal", [(["rows", "rows[]"], False)])):
            sv.call.return_value = {**sv.call.return_value, "kind": kind}
            lab.call("dump", "outline", {}, again=True)
            self.assertEqual(said(), want, kind)
        old = {"schema": {}, "checks": [], "answers": lab.snap}
        self.assertEqual(report.compare({**old, "version": "1.1.0"}, {**old, "version": "1.0.0"})["answers"], [], "текста нет, и сравнивать его не с чем")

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

    def test_hung_editor_is_stopped(self) -> None:
        """Один долгий ответ ещё не зависание, два подряд - зависание."""
        popen = subprocess.Popen
        with mock.patch.object(lsp.subprocess, "Popen", lambda a, **kw: popen([sys.executable, *self.program("time.sleep(60)")], **kw)):
            s = lsp.Lsp(Path("app"), self.ws, self.ws)
        try:
            self.assertEqual([(s.ask("m", {}, 0.2), s.proc.poll() is None)[1] for _ in range(2)], [True, False])
        finally:
            s.proc.kill()
            s.proc.wait()
            s.reader.join(5)
            for f in (s.proc.stdin, s.proc.stdout):
                f.close()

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

    def test_cached_program_is_checked(self) -> None:
        """Программа другой сборки не запускается, подменённая в кэше скачивается заново."""
        name, blob = release.asset(), b"program"
        good = {name: hashlib.sha256(blob).hexdigest()}
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(release, "fetch", return_value=blob) as fetch, mock.patch("builtins.print"), \
                mock.patch.object(release, "checksums", return_value=good) as sums:
            base = Path(tmp) / "v1.0.0"
            (base / "src/x").mkdir(parents=True)
            (base / "src/x/Cargo.toml").touch()
            (base / "src/.ok").touch()
            for spoil, downloads in ((lambda: None, 1), (lambda: None, 1), (lambda: (base / name).write_bytes(b"bad"), 2), ((base / f"{name}.sha256").unlink, 3), ((base / name).unlink, 4)):
                if downloads > 1:
                    spoil()
                self.assertEqual(release.get("1.0.0", Path(tmp))[0].read_bytes(), blob)
                self.assertEqual(fetch.call_count, downloads)
            for n, mark in enumerate((good[name].encode("utf-16"), b"\xff\xfe\x00", b""), 5):  # отметка записана не так, как пишет сканер
                (base / f"{name}.sha256").write_bytes(mark)
                self.assertEqual(release.get("1.0.0", Path(tmp))[0].read_bytes(), blob)
                self.assertEqual(fetch.call_count, n)
            sums.return_value = {name: "0" * 64}
            (base / name).unlink()
            self.assertRaises(release.Unavailable, release.get, "1.0.0", Path(tmp))
            self.assertFalse((base / name).exists())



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
            for text in (b'{"checks": [', b"{}", b"[]", b"null", b"\xff\xfe\x00", json.dumps({**rep("1.0.0", check("a")), "format": 1}).encode()):
                (Path(tmp) / "1.0.0/report.json").write_bytes(text)
                self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), full)
            old_path = Path(tmp) / "old.json"
            old_path.write_text(json.dumps({**rep("1.0.0", check("a")), "format": 1}), encoding="utf-8")
            self.assertRaisesRegex(SystemExit, "старого формата", scan.previous, mock.Mock(baseline=str(old_path)), "1.1.0")

    def test_checksums_are_not_text(self) -> None:
        with mock.patch.object(release, "fetch", return_value=b"\xff\xfe"):
            self.assertEqual(release.checksums("1.0.0"), {})

    def test_wrong_checksum_is_unavailable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(release, "checksums", return_value={release.asset(): "0"}), mock.patch.object(release, "fetch", return_value=b"x"), mock.patch("builtins.print"):
            self.assertRaisesRegex(release.Unavailable, "SHA-256", release.get, "1.0.0", Path(tmp))


class ScannerContracts(unittest.TestCase):
    def test_query_validate_fault_requires_platform_error(self) -> None:
        for text, sc in (
            ("HTTP 500: проверка успешна", {"results": [{"backend": "platform", "valid": True}]}),
            ("✗ Локальная проверка не выполнена: HTTP 500", {"results": [{"backend": "workspace_semantics", "diagnostics": []}]}),
            ("Проверка платформой 1С\n  пропущена\n\nЛокальная проверка\n  ✗ HTTP 500", None),
            ("Проверка платформой 1С\r\n  пропущена\r\n\r\nЛокальная проверка\r\n  ✗ HTTP 500", None),
        ):
            lab = Lab(None, [])
            lab.stands["faults"] = mock.Mock(alive=True)
            lab.call = lambda s, u, args, text=text, sc=sc: Answer(s, u, args, {"kind": "ok", "text": text, "sc": sc, "ms": 1}, [])  # type: ignore[method-assign]
            checks.faults(lab)
            self.assertEqual({c["id"]: c["status"] for c in lab.checks}["fault.e500.query validate"], "fail")

    def test_removed_actions_are_not_resurrected(self) -> None:
        make = lambda xs: units.params_of({"name": "query", "inputSchema": {"properties": {"action": {"type": "string", "enum": xs}, "query": {"type": "string"}}, "required": ["action"]}})  # noqa: E731
        self.assertNotIn("query execute", make(["validate", "schema"]))
        self.assertEqual(set(units.params_of({"name": "search", "inputSchema": {"oneOf": [{"properties": {"action": {"const": "status"}}}]}})), {"search status"})
        self.assertIn("execute run", units.params_of({"name": "execute", "inputSchema": {"properties": {"action": {"type": "string", "description": "check | run | eval."}}}}))
        ref_const = {"name": "query", "inputSchema": {"$defs": {"A": {"type": "string", "const": "validate"}}, "properties": {"action": {"$ref": "#/$defs/A"}}, "required": ["action"]}}
        self.assertEqual(set(units.params_of(ref_const)), {"query validate"})
        allof = {"name": "query", "inputSchema": {"properties": {"action": {"allOf": [{"enum": ["validate"]}, {"enum": ["validate", "execute"]}]}}, "required": ["action"]}}
        self.assertEqual(set(units.params_of(allof)), {"query validate"})
        allof_rev = {"name": "query", "inputSchema": {"properties": {"action": {"allOf": [{"enum": ["validate", "execute"]}, {"enum": ["validate"]}]}}, "required": ["action"]}}
        self.assertEqual(set(units.params_of(allof_rev)), {"query validate"})
        self.assertEqual(units.actions_in({"name": "query", "inputSchema": {"properties": {"action": {"type": "string", "description": "validate | execute | schema.", "pattern": "^[a-z_]+$"}}}}), ["validate", "execute", "schema"])
        self.assertEqual(units.actions_in({"name": "query", "inputSchema": {"properties": {"action": {"type": ["string", "null"], "description": "validate | execute | schema."}}}}), ["validate", "execute", "schema"])
        self.assertEqual(units.actions_in({"name": "query", "inputSchema": {"properties": {"action": {"type": "string", "description": "validate | execute | schema.", "not": {"const": "execute"}}}}}), ["validate", "schema"])
        self.assertEqual(units.actions_in({"name": "query", "inputSchema": {"properties": {"action": {"type": "integer"}}}}), [])
        self.assertEqual(report.enum(units.params_of({"name": "outline", "inputSchema": {"properties": {"mode": {"type": "string", "allOf": [{"enum": ["a"]}]}}}})["outline"]["params"]["mode"]), ["a"])
        self.assertEqual(report.enum(units.plain({"type": "string", "const": "a"}, {})), report.enum(units.plain({"type": "string", "allOf": [{"const": "a"}]}, {})))
        for act_schema in ({"const": "explain"}, {"oneOf": [{"const": "explain"}]}):
            single = units.params_of({"name": "query", "inputSchema": {"oneOf": [{"properties": {"action": act_schema, "plan": {"type": "string"}}, "required": ["action", "plan"]}]}})
            self.assertEqual(single["query explain"]["required"], ["plan"])
            self.assertIn("plan", single["query explain"]["params"])

    def test_protocol_and_soft_errors_are_not_valid_effect_or_deletion(self) -> None:
        e = next(e for e in EFFECTS if (e.tool, e.param) == ("graph callers", "edge_kinds"))
        bad = Answer("dump", e.tool, {}, {"kind": "protocol", "text": "internal error", "sc": None, "ms": 0}, [])
        good = Answer("dump", e.tool, {}, {"kind": "ok", "text": "", "sc": {"result": {"edges": [{"kind": "call"}]}}, "ms": 0}, [])
        self.assertFalse(e.test(bad, good))
        self.assertFalse(cut(bad, good))
        self.assertFalse(cut(Answer("dump", "search search_code", {}, {"kind": "protocol", "text": "Internal error: budget calculation failed", "sc": None, "ms": 1}, []), good))
        anchor_e = next(e for e in EFFECTS if e.param == "anchor_root_id")
        self.assertFalse(anchor_e.test(Answer("ext", "references", {}, {"kind": "ok", "text": "", "sc": {"outcome": "ambiguous", "declarations": [{}, {}]}, "ms": 1}, []), Answer("ext", "references", {}, {"kind": "ok", "text": "", "sc": {"outcome": "resolved"}, "ms": 1}, [])))
        self.assertFalse(index_checks.seen(bad, '!"status": "ok"'))
        for empty in (
            Answer("dump", "graph callers", {}, {"kind": "ok", "text": "{}", "sc": None, "ms": 0}, []),
            Answer("dump", "graph callers", {}, {"kind": "ok", "text": '{"result":{}}', "sc": None, "ms": 0}, []),
            Answer("dump", "graph callers", {}, {"kind": "ok", "text": "", "sc": {"result": None}, "ms": 0}, []),
            Answer("dump", "graph callers", {}, {"kind": "ok", "text": "", "sc": {"result": {"error": "internal", "detail": "SQL read error"}}, "ms": 0}, []),
        ):
            self.assertFalse(index_checks.seen(empty, "!Запуск/Прямо"))
        lab = Lab(None, [])
        lab.schema = {"graph callers": {"params": {"edge_kinds": {}}, "required": []}, "references": {"params": {"anchor_root_id": {}}, "required": []}}
        soft_err = Answer("dump", "graph callers", {}, {"kind": "ok", "text": "", "sc": {"result": {"error": "internal", "detail": "SQL read error"}}, "ms": 0}, [])
        lab.call = lambda s, u, args, **kw: (  # type: ignore[method-assign]
            bad if u == "references" and "anchor_root_id" in (args or {}) else Answer(s, u, args, {"kind": "ok", "text": "", "sc": {"outcome": "resolved"}, "ms": 1}, []) if u == "references"
            else soft_err if "edge_kinds" in (args or {}) else good
        )
        checks.params(lab)
        self.assertEqual([c["status"] for c in lab.checks], ["fail", "fail"])

    def test_shape_keeps_volatile_keys_and_valid_status(self) -> None:
        a = Answer("dump", "search search_code", {}, {"kind": "ok", "text": "", "sc": {"hits": [], "schema_version": "10"}, "ms": 0}, [])
        self.assertIn("schema_version", a.shape() or [])
        chk = Answer("live", "execute check", {}, {"kind": "ok", "text": "BSL check: Valid.", "sc": {"status": "valid", "valid": True, "contexts_checked": ["server"]}, "ms": 0}, [])
        self.assertIn("contexts_checked", chk.shape() or [])

    def test_live_object_key_order_and_event_log_column_order(self) -> None:
        log = {"mode": "ok", "path": "/metadata-structure", "body": {"meta_type": "Справочники", "name": "Договоры"}}
        obj = fake1c.reply(log["path"], log["body"])[1]
        obj["Реквизиты"] = [dict(reversed(list(r.items()))) for r in obj["Реквизиты"]]
        self.assertEqual(ExtraRows().wrong("metadata object", {}, {"object": obj}, [log]), [])
        elog = {"mode": "ok", "path": "/event-log", "body": {"limit": 100}}
        d = fake1c.reply(elog["path"], elog["body"])[1]
        d.update(returned=len(d["rows"]), columns=list(reversed(d["columns"])))
        self.assertTrue(ExtraRows().wrong("event_log", {}, d, [elog]))
        d2 = fake1c.reply(elog["path"], elog["body"])[1]
        d2["returned"] = len(d2["rows"])
        d2["rows"][0] = json.dumps(d2["rows"][0], ensure_ascii=False)
        self.assertTrue(ExtraRows().wrong("event_log", {}, d2, [elog]))
        self.assertEqual(rows.equal("записи", ["[1]"], [[1]]), ["записи: лишнее «[1] (str)»", "записи: нет «[1] (list)»"])

    def test_rules_good_example_refusal_and_jsonl_framing(self) -> None:
        lab, sv = Lab(None, []), mock.Mock()
        sv.call.side_effect = [{"kind": "ok", "text": "", "sc": {"findings": [{"code": "R"}]}, "ms": 0}, {"kind": "refusal", "text": "err", "sc": None, "ms": 0}, {"kind": "ok", "text": "", "sc": {"entries": [{"code": "R"}]}, "ms": 0}]
        lab.start = lambda *a: lab.stands.update(rules=sv) or lab.locks.update(rules=threading.Lock()) or sv  # type: ignore[method-assign]
        out = mock.Mock(stdout='{"rules": [{"code": "R", "description": "<p>Неправильно:</p><pre><code>А</code></pre><p>Правильно:</p><pre><code>Б</code></pre>"}]}', stderr="", returncode=0)
        with tempfile.TemporaryDirectory() as ws, mock.patch.object(rules, "cli", return_value=out), mock.patch.object(rules, "ready"), mock.patch.object(rules.stands, "project"), mock.patch.object(rules.stands, "workspace"):
            rules.run(lab, Path("app"), Path(ws))
        self.assertEqual({c["id"]: c["status"] for c in lab.checks}["rule.R.верный"], "fail")
        files = "\n".join(json.dumps({"type": "file", "path": p, "diagnostics": []}) for p in m.dump_files() if p.endswith(".bsl"))
        for stream, want in (
            (files, "fail"),
            ('{"type": "start"}\n{"type": "done"}', "fail"),
            ('{"type": "start"}\n' + files, "fail"),
            (files + '\n{"type": "done"}', "fail"),
            ('{"type": "start"}\n' + files + '\n{"type": "done"}\n{"type": "done"}', "fail"),
            ('{"type": "start"}\n{"type": "new"}\n' + files + '\n{"type": "done"}', "pass"),  # событие, о котором сканер ещё не знает
            ('{"type": "start"}\n{"new": 1}\n' + files + '\n{"type": "done"}', "fail"),
        ):
            lab2 = Lab(None, [])
            lab2.call = lambda *a, **kw: Answer("dump", "diagnostics file", {}, {"kind": "ok", "text": "", "sc": {"findings": [], "aggregates": []}, "ms": 0}, [])  # type: ignore[method-assign]
            calls = iter([mock.Mock(stdout="{}", stderr="", returncode=0), mock.Mock(stdout=stream, stderr="", returncode=0)])
            with tempfile.TemporaryDirectory() as ws, mock.patch.object(rules, "cli", side_effect=lambda *a, **kw: next(calls, mock.Mock(stdout="", stderr="", returncode=0))), mock.patch.object(rules.subprocess, "Popen") as popen:
                popen.return_value = mock.Mock(stdout=mock.Mock(), stderr=mock.Mock(read=lambda: b""), wait=lambda: 0)
                rules.commands(lab2, Path("app"), Path(ws))
            self.assertEqual({c["id"]: c["status"] for c in lab2.checks}["cli.jsonl"], want)

    def test_refusal_names_runs_after_late_calls_and_concurrent_call_is_cached(self) -> None:
        lab, sv = Lab(None, []), mock.Mock()
        sv.call.return_value = {"kind": "ok", "text": "", "sc": {}, "ms": 1}
        lab.stands["dump"], lock = sv, threading.Lock()
        lab.locks["dump"] = lock
        lock.acquire()
        got: list[Answer] = []
        ts = [threading.Thread(target=lambda: got.append(lab.call("dump", "metadata object", {"object_type": "Перечисление"}))) for _ in range(2)]
        for t in ts:
            t.start()
        time.sleep(0.05)
        lock.release()
        for t in ts:
            t.join()
        self.assertEqual(sv.call.call_count, 1)
        self.assertIs(got[0], got[1])
        lab.calls["late"] = Answer("live", "event_log", {}, {"kind": "refusal", "text": "use get_old_tool", "sc": None, "ms": 0}, [])
        checks.unchecked(lab)
        self.assertEqual({c["id"]: c["status"] for c in lab.checks}["refusal.names"], "fail")

    def test_summary_lists_regressed_id_and_invalid_baseline_json_fails(self) -> None:
        old, new = rep("1.0.0", check("t.tz.effect", tool="t")), rep("1.1.0", check("t.tz.effect", "fail", tool="t"))
        diff = report.compare(new, old)
        scan.stops(new, old, diff, [])
        self.assertIn("t.tz.effect", report.summary(new, diff))
        with tempfile.TemporaryDirectory() as ws:
            for name, raw in (("empty.json", "{}"), ("shell.json", '{"version":"1.0.0","checks":[],"schema":{},"answers":{}}'), ("cut.json", '{"version": "1.0')):
                bad = Path(ws) / name
                bad.write_text(raw, encoding="utf-8")
                self.assertRaises(SystemExit, scan.previous, argparse.Namespace(baseline=str(bad), binary=None, publish=False), "")

    def test_version_crash_stops_without_baseline_and_lsp_folds_comments(self) -> None:
        with mock.patch.object(release.subprocess, "run", return_value=mock.Mock(stdout="", stderr="panicked", returncode=101)):
            line, crashed_flag = release.binary_version_info(Path("app"))
            self.assertEqual(outcome(None, rep("1.1.0-local", check("cli.version")), rep("1.1.0-local", check("cli.version")), keys=("--binary", sys.executable, "--baseline", "no"))[0], 2)
            self.assertEqual(outcome(None, rep("1.1.0-local", check("cli.version")), rep("1.1.0-local", check("cli.version", "fail", actual="bad version")), keys=("--binary", sys.executable, "--baseline", "no"))[0], 2)
        self.assertTrue(crashed_flag)
        r = rep("1.1.0", check("cli.version", "fail", actual=line, crash=True))
        self.assertEqual(outcome(None, r, rep("1.1.0", check("cli.version")), keys=("--baseline", "no"))[0], 2)
        self.assertEqual(lsp.folds("Код\n// конец"), [])
        self.assertEqual(lsp.folds("// а\n// б"), [(0, 1)])
        self.assertEqual(lsp.folds("// а\n// б\nКод\n// в"), [(0, 1)])

    def test_isolated_restart_crash_does_not_mark_server_down(self) -> None:
        lab = Lab(None, [])
        sv = mock.Mock(alive=True, late=0, closed=False)
        sv.call.return_value = {"kind": "refusal", "text": "cache", "sc": None, "ms": 0}
        sv.close.return_value = 0
        sv.tail.return_value = ""
        with tempfile.TemporaryDirectory() as ws, mock.patch("bslmap.lab.Server", side_effect=[sv, sv, Down('initialize не удался: {"dead": 101}')] + [sv] * 6), mock.patch.object(index_checks, "ready"):
            checks.guard(lab, index_checks.restart, Path("app"), Path(ws))
            index_checks.protocol(lab)
        self.assertEqual(lab.fallen, [])
        self.assertTrue(any(c["id"] == "second.graph" and c["status"] == "fail" and c.get("crash") for c in lab.checks))

    def test_initialize_error_and_stdin_write_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as ws:
            p = Path(ws) / "init_err.py"
            p.write_text("import json,sys\nfor line in sys.stdin:\n m=json.loads(line)\n if 'id' in m: print(json.dumps({'id':m['id'],'error':{'code':-32603,'message':'no'}}),flush=True)\n", encoding="utf-8")
            self.assertRaises(Down, Server, Path(sys.executable), [str(p)], Path(ws) / "h1")
            p2 = Path(ws) / "hang_stdin.py"
            p2.write_text("import json,sys,time,subprocess\nm=json.loads(sys.stdin.readline());subprocess.Popen([sys.executable,'-c','import time;time.sleep(5)'],cwd=sys.prefix,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL);print(json.dumps({'id':m['id'],'result':{}}),flush=True);time.sleep(5)\n", encoding="utf-8")
            sv = Server(Path(sys.executable), [str(p2)], Path(ws) / "h2")
            t0 = time.monotonic()
            try:
                res = sv.call("diagnostics", {"action": "snippet", "code": "a" * 1048576}, 0.25)
                self.assertEqual(res["kind"], "timeout")
            finally:
                sv.close()
            self.assertLess(time.monotonic() - t0, 2.0)


if __name__ == "__main__":
    unittest.main()
