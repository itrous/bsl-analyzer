"""Правила диагностики на примерах из их собственных описаний и сверка MCP с командной строкой."""

from __future__ import annotations

import html
import json
import re
import subprocess
import threading
import time
from collections import Counter
from pathlib import Path
from typing import Any, Iterable
from xml.etree import ElementTree

from . import model as m, stands
from .lab import Lab
from .server import Down, Server, clean_env, crashed, ready
from .units import variants

BAD = re.compile("еправильн|е рекоменд|рабатыван|шибочн|лохо|отмечает|некорректн", re.I)
NEEDS_OBJECTS = {"UnresolvedMetadataPath", "DocCommentRefLink"}  # в примере «Правильно» названы объекты, которых в эталоне нет
GOOD = re.compile("^правильн|^корректн|исправлен|^рекоменд|^лучше|^хорошо", re.I)


def cli(binary: Path, args: list[str], home: Path, **kw: Any) -> subprocess.CompletedProcess:
    limit = min(120, Server.until - time.monotonic())
    if limit <= 0:
        raise Down(f"время прогона вышло, команда {args[0]} не запускалась")
    try:
        r = subprocess.run([str(binary), *args], capture_output=True, text=True, encoding="utf-8", errors="replace", env=clean_env(home), stdin=subprocess.DEVNULL, timeout=limit, **kw)
    except subprocess.TimeoutExpired as exc:
        raise Down(f"команда {args[0]} не завершилась за {limit:.0f} с") from exc
    if crashed(r.returncode):
        raise Down(f"команда {args[0]} упала, код {r.returncode}: {(r.stderr or r.stdout)[-400:]}")
    return r


def examples(text: str) -> list[tuple[str, str]]:
    """[(подпись перед примером, код)] из описания правила в HTML."""
    out, label = [], ""
    for x in re.finditer(r"<(h\d|p|li)(?=[ >])[^>]*>(.*?)</\1>|<pre><code[^>]*>(.*?)</code></pre>", text, re.S):
        if x[3] is not None:
            out.append((label, html.unescape(x[3])))
        else:
            label = re.sub("<[^>]+>", "", x[2]).strip()
    return out


def run(lab: Lab, binary: Path, ws: Path) -> None:
    r = cli(binary, ["rules", "export", "--format", "json"], ws / "home_rules_cli")
    try:
        data = json.loads(r.stdout)
        rules = data["rules"] if isinstance(data, dict) else data
    except (ValueError, KeyError):
        rules = []
    lab.add("cli.rules_export", "rules export печатает правила", bool(rules) and r.returncode == 0 and not twice(x["code"] for x in rules), tool="cli rules", area="tool", cause="cli", expected="код 0 и JSON со списком правил, каждое один раз", actual=f"код {r.returncode}, повторы: {twice(x['code'] for x in rules)}\n{r.stderr[-600:]}")
    if not rules:
        return
    toml = stands.TOML + "\n[diagnostics.parameters]\n" + "".join(f"{x['code']} = true\n" for x in rules)
    root = stands.project(ws / "rules", toml=toml)
    ready(lab.start("rules", binary, stands.workspace(root, ws / "cache_rules"), ws))
    kw: dict[str, Any] = {"tool": "diagnostics snippet", "area": "rule", "table": "Правила диагностики"}
    shown = 0
    for x in rules:
        code, pairs = x["code"], examples(x.get("description") or "")
        shown += any(BAD.search(label) for label, _ in pairs)
        lab.add(f"rule.{code}.есть", f"{code}: правило есть", True, area="rule", expected="правило в rules export")

        def fires(text: str) -> tuple[bool, bool, Any]:
            a = lab.call("rules", "diagnostics snippet", {"code": text, "codes": [code], "min_severity": "hint"})
            ok = a.ok and isinstance(a.result.get("findings"), list)
            return ok, bool(a.result.get("findings")) if ok else False, a
        bad = [fires(c) for label, c in pairs if BAD.search(label)]
        good = [fires(c) for label, c in pairs if GOOD.search(label)]
        if not bad:
            lab.add(f"rule.{code}.пример", f"{code}: примера нет", None, cause="rule-lost", note="в описании правила нет примера «Неправильно»", **kw)
        else:
            hit = any(f for _, f, _ in bad)
            answered = any(ok for ok, _, _ in bad)
            lab.add(f"rule.{code}.пример", f"{code}: срабатывает на своём примере", True if hit else (False if not answered else None), cause="rule-lost", sev="major", call=bad[0][2], expected=f"находка {code} на примере «Неправильно» из описания правила", note="" if hit or not answered else "на отдельном фрагменте не срабатывает: возможно, нужны метаданные или форма", **kw)
        wrong = [a for ok, f, a in good if not ok or f]
        if not good or code in NEEDS_OBJECTS:
            lab.add(f"rule.{code}.верный", f"{code}: примера нет", None, cause="rule-false", sev="minor", note="в описании правила нет подходящего примера «Правильно»", **kw)
        else:
            lab.add(f"rule.{code}.верный", f"{code}: молчит на примере «Правильно»", not wrong, cause="snippet-wrapper" if code == "ConsecutiveEmptyLines" else "rule-false", sev="minor", call=(wrong or [good[0][2]])[0], expected="находок этого правила нет", **kw)
    lab.add("rules.examples", "В описаниях правил есть примеры", shown * 2 > len(rules), tool="cli rules", area="rule", table="Правила диагностики", cause="cli", expected="пример «Неправильно» хотя бы у половины правил", actual=f"правил {len(rules)}, с примером {shown}")
    catalog = lab.call("rules", "diagnostics catalog", {})
    lab.add("rules.catalog", "catalog и rules export перечисляют одно и то же", named(catalog.data.get("entries", [])) == named(rules), tool="diagnostics catalog", area="rule", table="Правила диагностики", cause="cli", call=catalog, expected=f"{len(rules)} правил")


def twice(rows: Iterable[Any]) -> list[Any]:
    return [k for k, n in Counter(rows).items() if n > 1]


def named(rules: list[dict]) -> list[tuple[str, list[str]]]:
    """Правила с метками, по порядку имён."""
    return sorted((x["code"], sorted(x.get("tags") or [])) for x in rules)


def module(path: str) -> str:
    return path.replace("\\", "/").split("src/cf/")[-1]


def listed(fmt: str, text: str) -> Counter[Any]:
    """Находки отчёта: (модуль, правило, строка от нуля), а в json их число по модулям. Пусто: файла нет или он не разобрался."""
    try:
        if fmt == "junit":
            top = ElementTree.fromstring(text.encode("utf-8"))
            found = Counter((module(c.attrib["classname"]), *(lambda x: (x[1], int(x[2]) - 1))(re.match(r"(\w+) \[(\d+):", c.attrib["name"]))) for c in top.iter("testcase"))
            return found if all(int(x.attrib["tests"]) == len(list(x.iter("testcase"))) for x in [top, *top.iter("testsuite")]) else Counter()
        data = json.loads(text)
        if fmt == "json":
            return Counter({module(x["file"]): x["issues"] for x in data["diagnostics"]}) if not twice(x["file"] for x in data["diagnostics"]) else Counter()
        return Counter((module(p["artifactLocation"]["uri"]), x["ruleId"], p["region"]["startLine"] - 1) for run in data["runs"] for x in run["results"] for p in [x["locations"][0]["physicalLocation"]])
    except (ValueError, KeyError, TypeError, AttributeError, IndexError, ElementTree.ParseError):
        return Counter()


def commands(lab: Lab, binary: Path, ws: Path) -> None:
    """Командная строка: форматы отчёта, коды возврата, совпадение с MCP."""
    home, root = ws / "home_cli", stands.project(ws / "cli")
    kw: dict[str, Any] = {"area": "tool", "cause": "cli"}
    r = cli(binary, ["contract"], home)
    try:
        contract = json.loads(r.stdout)
    except ValueError:
        contract = {}
    lab.add("cli.contract", "contract печатает JSON", bool(contract.get("mcp")) and r.returncode == 0, tool="cli contract", expected="код 0 и JSON с разделами mcp и cli", actual=f"код {r.returncode}\n{r.stderr[-400:] or r.stdout[:200]}", **kw)
    lab.cli_contract = contract
    if contract:
        declared = {t["name"]: {p["name"] for p in t["params"]} for part in ("tools", "opt_in_tools") for t in contract["mcp"]["profiles"]["workspace"][part]}
        served: dict[str, set] = {}
        for name, t in lab.served.items():
            if name in declared:
                served[name] = {p for v in variants(t["inputSchema"]) for p in v["properties"]}
        odd = {n: sorted(declared[n] ^ served[n]) for n in served if declared[n] != served[n]}
        lab.add("cli.contract.params", "contract и tools/list называют одни параметры", not odd, tool="cli contract", expected="одинаковые списки", actual=json.dumps(odd, ensure_ascii=False), **{**kw, "cause": "contract-differs"})
    r = cli(binary, ["analyze", "-s", str(root), "--format=jsonl"], home)
    found: dict[str, Counter] = {}
    broken, events, kinds = "", [], []
    try:
        for line in r.stdout.splitlines():
            e = json.loads(line)
            kind = e.get("type")
            kinds.append(kind)
            if kind == "file":
                rel = module(e["path"])
                events += [rel, *(f"{rel}: {json.dumps(d, ensure_ascii=False, sort_keys=True)}" for d in e["diagnostics"])]
                found[rel] = Counter((d["code"], d.get("start_line")) for d in e["diagnostics"])
        if not (all(isinstance(k, str) and k for k in kinds) and "file" in kinds and kinds[0] == "start" and kinds[-1] == "done" and not {"start", "done"} & set(kinds[1:-1])):
            broken = f"порядок событий: {kinds[:4]} … {kinds[-2:]}"
    except (ValueError, KeyError, TypeError, AttributeError) as x:
        broken = repr(x)
    lab.add("cli.jsonl", "analyze --format jsonl: каждая строка - JSON", not broken, tool="cli analyze", expected="события start, file, done", actual=broken, **kw)
    lab.add("cli.analyze", "analyze проверяет все модули", r.returncode == 0 and found.keys() == {p for p in m.dump_files() if p.endswith(".bsl")} and not twice(events), tool="cli analyze", expected="код 0 и одно событие на каждый модуль, находки без повторов", actual=f"код {r.returncode}, модулей {len(found)}, повторы: {twice(events)[:3]}\n{r.stderr[-300:]}", **kw)
    diff = []
    for rel, want in found.items():
        a = lab.call("dump", "diagnostics file", {"path": rel, "root_id": "", "min_severity": "hint", "max_findings": 10000})
        got = Counter((f["code"], f["location"]["range"]["start_line"]) for f in a.result.get("findings", []))
        if got != want:
            diff.append(f"{rel}: только MCP {sorted((got - want))[:3]}, только analyze {sorted((want - got))[:3]}")
    total = lab.call("dump", "diagnostics workspace", {})
    for x in total.result.get("aggregates") or []:  # сводка показывает не все правила, но по показанным числа те же
        want = [sum(n for c in found.values() for (code, _), n in c.items() if code == x["code"]), sum(any(code == x["code"] for code, _ in c) for c in found.values())]
        if [x["count"], x["files_affected"]] != want:
            diff.append(f"сводка, {x['code']}: находок и файлов {[x['count'], x['files_affected']]}, а у analyze {want}")
    lab.add("cli.same_as_mcp", "analyze и diagnostics file находят одно и то же", bool(found) and not diff, tool="diagnostics file", area="answer", table="Правила диагностики", cause="cli-mcp-differ", expected="одинаковые правила и строки в каждом модуле", actual="\n".join(diff[:6]))
    out = ws / "reports"
    for fmt in ("sarif", "json", "junit"):
        r = cli(binary, ["analyze", "-s", str(root), "-r", fmt, "-o", str(out / fmt)], home)
        files = [p for p in (out / fmt).rglob("*") if p.is_file()]
        got = listed(fmt, files[0].read_text(encoding="utf-8", errors="replace")) if files else Counter()
        want = Counter({rel: sum(c.values()) for rel, c in found.items()}) if fmt == "json" else Counter({(rel, *k): n for rel, c in found.items() for k, n in c.items()})
        lab.add(f"cli.report.{fmt}", f"Отчёт {fmt} записан", r.returncode == 0 and bool(got) and got == want, tool="cli analyze", param=None, expected="файл отчёта с теми же находками, что в jsonl", actual=f"код {r.returncode}, файлов {len(files)}, лишнее {list((got - want).items())[:3]}, нет {list((want - got).items())[:3]}\n{r.stderr[-300:]}", **kw)
    conf = root / "bsl-analyzer.toml"
    r = cli(binary, ["check-config", "--config", str(conf)], home)
    lab.add("cli.check_config", "check-config принимает верный файл", r.returncode == 0, tool="cli check-config", expected="код 0", actual=(r.stdout + r.stderr)[-400:], **kw)
    conf.write_text(stands.TOML + "\n[diagnostics.parameters.LineLength]\nmaxLineLenght = 5\n", encoding="utf-8")
    r = cli(binary, ["check-config", "--config", str(conf)], home)
    lab.add("cli.config_typo", "Опечатка в параметре правила замечена", "maxLineLenght" in r.stdout + r.stderr, tool="cli check-config", table="bsl-analyzer.toml", expected="предупреждение, где названо maxLineLenght", actual=(r.stdout + r.stderr)[-400:], **{**kw, "cause": "config-typo"})
    p = subprocess.Popen([str(binary), "contract"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=clean_env(home))
    hung = threading.Event()
    limit = threading.Timer(min(60, max(Server.until - time.monotonic(), 1)), lambda: (hung.set(), p.kill()))
    limit.start()
    p.stdout.close()  # type: ignore[union-attr]  # до первой строки: иначе программа могла бы успеть вывести всё
    err = p.stderr.read().decode("utf-8", "replace")  # type: ignore[union-attr]
    code = p.wait()
    limit.cancel()
    crash = not hung.is_set() and (crashed(code) and code != -13 or "panicked" in err)  # -13 - SIGPIPE, это и есть тихое завершение
    lab.add("cli.pipe", "Закрытый вывод не роняет программу", not hung.is_set() and not crash, crash=crash, tool="cli contract", sev="minor", expected="тихое завершение, как у grep | head", actual=f"{'не завершилась за 60 с' if hung.is_set() else f'код {code}'}\n{err[-500:]}", **{**kw, "cause": "cli-pipe"})
