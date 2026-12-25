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
from typing import Any
from xml.etree import ElementTree

from . import model as m, stands
from .lab import Lab
from .server import Down, Server, clean_env, crashed, ready
from .units import variants

BAD = re.compile("еправильн|е рекоменд|рабатыван|шибочн|лохо|отмечает|некорректн", re.I)
NEEDS_OBJECTS = {"UnresolvedMetadataPath"}  # в примере «Правильно» названы объекты, которых в эталоне нет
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
    lab.add("cli.rules_export", "rules export печатает правила", bool(rules) and r.returncode == 0, tool="cli rules", area="tool", cause="cli", expected="код 0 и JSON со списком правил", actual=f"код {r.returncode}\n{r.stderr[-600:]}")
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

        def fires(text: str) -> tuple[bool, Any]:
            a = lab.call("rules", "diagnostics snippet", {"code": text, "codes": [code], "min_severity": "hint"})
            return bool(a.result.get("findings")), a
        bad = [fires(c) for label, c in pairs if BAD.search(label)]
        good = [fires(c) for label, c in pairs if GOOD.search(label)]
        if not bad:
            lab.add(f"rule.{code}.пример", f"{code}: примера нет", None, cause="rule-lost", note="в описании правила нет примера «Неправильно»", **kw)
        else:
            hit = any(f for f, _ in bad)
            lab.add(f"rule.{code}.пример", f"{code}: срабатывает на своём примере", True if hit else None, cause="rule-lost", sev="major", call=bad[0][1], expected=f"находка {code} на примере «Неправильно» из описания правила", note="" if hit else "на отдельном фрагменте не срабатывает: возможно, нужны метаданные или форма", **kw)
        wrong = [a for f, a in good if f]
        if not good or code in NEEDS_OBJECTS:
            lab.add(f"rule.{code}.верный", f"{code}: примера нет", None, cause="rule-false", sev="minor", note="в описании правила нет подходящего примера «Правильно»", **kw)
        else:
            lab.add(f"rule.{code}.верный", f"{code}: молчит на примере «Правильно»", not wrong, cause="snippet-wrapper" if code == "ConsecutiveEmptyLines" else "rule-false", sev="minor", call=(wrong or [good[0][1]])[0], expected="находок этого правила нет", **kw)
    lab.add("rules.examples", "В описаниях правил есть примеры", shown * 2 > len(rules), tool="cli rules", area="rule", table="Правила диагностики", cause="cli", expected="пример «Неправильно» хотя бы у половины правил", actual=f"правил {len(rules)}, с примером {shown}")
    catalog = lab.call("rules", "diagnostics catalog", {})
    lab.add("rules.catalog", "catalog и rules export перечисляют одно и то же", {e["code"] for e in catalog.data.get("entries", [])} == {x["code"] for x in rules}, tool="diagnostics catalog", area="rule", table="Правила диагностики", cause="cli", call=catalog, expected=f"{len(rules)} правил")


def listed(fmt: str, text: str) -> bool:
    """Есть ли в отчёте находки: в эталоне они есть всегда."""
    try:
        if fmt == "junit":
            return ElementTree.fromstring(text.encode("utf-8")).find(".//testcase") is not None
        data = json.loads(text)
        return any(x.get("results") for x in data["runs"]) if fmt == "sarif" else bool(data["diagnostics"])
    except (ValueError, KeyError, TypeError, AttributeError, ElementTree.ParseError):
        return False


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
    broken = ""
    try:
        for line in r.stdout.splitlines():
            e = json.loads(line)
            if e.get("type") == "file":
                rel = Path(e["path"]).as_posix().split("/src/cf/")[-1]
                found[rel] = Counter((d["code"], d.get("start_line")) for d in e["diagnostics"])
    except (ValueError, KeyError) as x:
        broken = repr(x)
    lab.add("cli.jsonl", "analyze --format jsonl: каждая строка - JSON", not broken, tool="cli analyze", expected="события start, file, done", actual=broken, **kw)
    lab.add("cli.analyze", "analyze проверяет все модули", r.returncode == 0 and len(found) >= sum(p.endswith(".bsl") for p in m.dump_files()), tool="cli analyze", expected="код 0 и событие на каждый модуль", actual=f"код {r.returncode}, модулей {len(found)}\n{r.stderr[-300:]}", **kw)
    diff = []
    for rel, want in found.items():
        a = lab.call("dump", "diagnostics file", {"path": rel, "root_id": "", "min_severity": "hint", "max_findings": 10000})
        got = Counter((f["code"], f["location"]["range"]["start_line"]) for f in a.result.get("findings", []))
        if got != want:
            diff.append(f"{rel}: только MCP {sorted((got - want))[:3]}, только analyze {sorted((want - got))[:3]}")
    lab.add("cli.same_as_mcp", "analyze и diagnostics file находят одно и то же", bool(found) and not diff, tool="diagnostics file", area="answer", table="Правила диагностики", cause="cli-mcp-differ", expected="одинаковые правила и строки в каждом модуле", actual="\n".join(diff[:6]))
    out = ws / "reports"
    for fmt in ("sarif", "json", "junit"):
        r = cli(binary, ["analyze", "-s", str(root), "-r", fmt, "-o", str(out / fmt)], home)
        files = [p for p in (out / fmt).rglob("*") if p.is_file()]
        good = r.returncode == 0 and bool(files) and listed(fmt, files[0].read_text(encoding="utf-8", errors="replace"))
        lab.add(f"cli.report.{fmt}", f"Отчёт {fmt} записан", good, tool="cli analyze", param=None, expected="файл отчёта с находками", actual=f"код {r.returncode}, файлов {len(files)}\n{r.stderr[-300:]}", **kw)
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
