"""Сборка отчёта, сравнение с прошлой версией, HTML-карта и черновики issue."""

from __future__ import annotations

import datetime
import json
import platform
import re
from pathlib import Path
from typing import Any

from . import model
from .causes import cause
from .checks import BAD_VALUES, NO_LEVEL
from .fake1c import FAULTS
from .lab import AREAS, EMPTY, SHORTAGE, SOURCES, Lab
from .stands import TITLES
from .units import GROUPS

FORMAT = 2
HERE = Path(__file__).resolve().parent
SEV = {"crit": 0, "major": 1, "minor": 2}
SERVER = ("server.start", "server.alive")
QUIET = ("source", "speed")  # на выпуск не влияют: зависят от текста исходников и от скорости машины


# Без ответа на эти вызовы целый раздел проверок молча пропадает или проходит впустую.
GATES = ("cli.version", "cli.rules_export", "cli.contract", "cli.analyze", "lsp.initialize", "http.initialize", "server.ready")


def blocked(rep: dict[str, Any]) -> list[str]:
    """Разделы, которых не проверить: первый же вызов не прошёл."""
    fine = (rep.get("verdict") or {}).get("accepted") or {}  # намеренное изменение: в прошлой версии проверка проходила
    return [c["title"] + (f" ({c['tool']})" if c.get("tool") else "") for c in rep["checks"] if c["status"] == "fail" and c["id"] not in fine and (c["id"] in GATES or c["id"].endswith(".answers"))]


def cut(rep: dict[str, Any]) -> list[str]:
    """Почему отчёт неполный: упал сервер, сломалась проверка или не прошла самопроверка сканера. Такому отчёту верить нельзя."""
    return [c["title"] for c in rep["checks"] if c["status"] == "fail" and (c["id"] in SERVER or blind(c) or c["cause"] == "scanner-crash" and c["area"] not in QUIET)]


def blind(c: dict[str, Any]) -> bool:
    """Самопроверка сканера. Её сбой значит, что проверено не всё, а в самой программе ничего не отвалилось."""
    return c["cause"] == "scanner"


def build(lab: Lab, static: dict[str, Any], version: str, version_line: str, seconds: float) -> dict[str, Any]:
    seen: dict[str, int] = {}
    for c in lab.checks:
        n = seen[c["id"]] = seen.get(c["id"], 0) + 1
        if n > 1:
            c["id"] += f"#{n}"
        c["at"] = c.get("at") or default_at(c, static)
        if not c["at"]:
            del c["at"]
    return {"format": FORMAT, "version": version, "version_line": version_line, "platform": f"{platform.system()} {platform.machine()}",
            "date": datetime.datetime.now().astimezone().isoformat(timespec="minutes"), "seconds": round(seconds, 1), "calls": len(lab.calls),
            "schema": {n: {"description": t.get("description") or "", "params": {p: {"type": kind(s), "description": s.get("description") or "", "enum": enum(s)} for p, s in lab.params(n).items()},
                           "required": lab.required(n)} for n, t in sorted(lab.schema.items())},
            "static": static, "checks": sorted(lab.checks, key=lambda c: c["id"]), "answers": lab.snap}


def default_at(c: dict[str, Any], static: dict[str, Any]) -> str | None:
    t = static.get("tools", {}).get(c.get("tool") or "")
    if t:
        p = t["params"].get(c.get("param") or "", {})
        return p.get("at") or f"{t['handler']['file']}:{t['handler']['line']}"
    return None


def kind(s: dict[str, Any]) -> str:
    t = s.get("type") or next((x.get("type") for x in s.get("anyOf", []) if x.get("type") != "null"), None) or "любой"
    if isinstance(t, list):
        t = next((x for x in t if x != "null"), "любой")
    if t == "array":
        return f"array<{kind(s.get('items') or {})}>"
    return t


def enum(s: dict[str, Any]) -> list[Any]:
    items = s.get("items") or {}
    raw = s.get("enum") or ([s["const"]] if "const" in s else items.get("enum") or ([items["const"]] if "const" in items else []))
    return [v for v in raw if v is not None]    # null - параметр можно не задавать


# ─────────────────────────── сравнение версий ───────────────────────────────

def picky(checks: dict[str, Any], unit: str, param: str) -> bool:
    """Чужое значение отклонялось и раньше. Параметр общий на весь инструмент: если у этого действия такой проверки нет, смотрим остальные."""
    end, tool = f".{param}.bad_value", unit.split(" ")[0]
    said = {i[:-len(end)]: c["status"] == "pass" for i, c in checks.items() if i.endswith(end) and i[:-len(end)].split(" ")[0] == tool}
    if param == "action" and f"{tool}.unknown_action" in checks:
        said[tool] = checks[f"{tool}.unknown_action"]["status"] == "pass"
    return said.get(unit, bool(said) and all(said.values()))


def _same_val(a: Any, b: Any) -> bool:
    if isinstance(a, bool) != isinstance(b, bool):
        return False
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(_same_val(x, y) for x, y in zip(a, b))
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(_same_val(a[k], b[k]) for k in a)
    return a == b


def accepted(old: dict[str, Any], unit: str, param: str) -> list[Any]:
    """Значения, с которыми вызов прошлой версии удался. Чужое, о котором сказано в самом ответе, не в счёт."""
    alien = [v for _, p, v, _ in BAD_VALUES if p == param] + [NO_LEVEL] * (param == "level")
    given = [(x["args"] or {}).get(param) for x in old["answers"].values() if x["tool"] == unit and x["fields"] is not None]
    vals = [x for v in given if not any(_same_val(v, a) for a in alien) for x in (v if isinstance(v, list) else [v]) if isinstance(x, (str, int, float, bool))]
    out: list[Any] = []
    for x in sorted(vals, key=lambda v: (type(v).__name__, str(v))):
        if not any(_same_val(x, y) for y in out):
            out.append(x)
    return out


def gone(diff: dict[str, Any]) -> list[tuple[str, str]]:
    """[(id, что не так)] помимо сбоев проверок: схема, поля ответов, проверки, которых не стало."""
    return [(s["id"], s["what"]) for s in diff["schema"] if s["bad"]] + [(f["id"], "теперь нет или пусто в каждом ответе") for f in diff["fields"]] \
        + [(c["id"], "проверка раньше проходила, а теперь не выполнилась") for c in diff["vanished"]] + [(c["id"], "проверка раньше проходила, а теперь пропущена") for c in diff["skipped"]]


def confirm(rep: dict[str, Any], again: dict[str, Any], old: dict[str, Any] | None) -> None:
    """Сбоем считается то, что не прошло оба раза, и падение отдельного процесса в любом из них. Остальное помечается как нестабильное:
    проверка - flaky, а схема, поля ответов и пропавшие проверки перечислены в rep["unstable"]. Без прошлой версии (old = None) пропасть им неоткуда."""
    nothing: dict[str, Any] = {"schema": [], "fields": [], "vanished": [], "skipped": []}
    one, two = (compare(r, old) if old else nothing for r in (rep, again))
    mine, other = {c["id"] for c in rep["checks"]}, {c["id"]: c for c in again["checks"]}
    step = lambda c: ".".join(c["id"].split(".")[:3])  # noqa: E731 - дальше в id место в коде, а сломаться проверка могла в разных местах
    broken = [step(c) for c in again["checks"] if c["cause"] == "scanner-crash"]
    for c in rep["checks"]:
        twin = other.get(c["id"])
        if c["cause"] == "scanner-crash" and step(c) in broken:
            continue
        if twin and (c.get("crash") and twin["status"] != "fail" or twin.get("crash") and c["status"] != "fail"):
            c.update({} if c.get("crash") else twin, note="Случилось в одном из двух прогонов.")
            continue
        if c["status"] == "fail" and (twin["status"] == "pass" if twin else c["cause"] == "scanner-crash"):
            c.update(status="pass", flaky=True, note="Из двух прогонов прошла в одном.")
        elif twin and twin["status"] == "fail" and c["status"] == "skip":  # не прошла ни разу
            c.update(twin)
        elif twin and twin["status"] == "fail" and c["status"] == "pass":
            c.update(flaky=True, note="Из двух прогонов прошла в одном.")
        elif twin and {c["status"], twin["status"]} == {"pass", "skip"}:
            c.update({**(twin if c["status"] == "skip" else c), "flaky": True, "note": "Из двух прогонов прошла в одном, в другом пропущена."})
    # Если проверка сломалась один раз, следующие за ней в первом прогоне не выполнились: берём их из второго.
    rep["checks"] = sorted(rep["checks"] + [c for i, c in other.items() if i not in mine and c["cause"] != "scanner-crash"], key=lambda c: c["id"])
    rep["schema"] = {**again["schema"], **rep["schema"]}  # tools/list мог не ответить один раз
    # Параметр, который несовместим только в первом прогоне, берём из второго.
    mine, other = ({(s["tool"], s.get("param")) for s in d["schema"] if s["bad"]} for d in (one, two))
    for tool, param in mine:
        if param and not other & {(tool, param), (tool, None)}:
            x, y = rep["schema"][tool], again["schema"][tool]
            x["params"] = {**{k: v for k, v in x["params"].items() if k != param}, **{k: v for k, v in y["params"].items() if k == param}}
            x["required"] = [p for p in x["required"] if p != param] + [p for p in y["required"] if p == param]
    for key, b in again["answers"].items():
        a = rep["answers"].setdefault(key, b)
        both = [f for f in (a.get("fields"), b.get("fields")) if f is not None]
        a["fields"] = sorted(set().union(*both)) if both else None
    stay = {i for i, _ in gone(compare(rep, old) if old else nothing)} | {c["id"] for c in rep["checks"] if c["status"] == "fail" or c.get("flaky")}
    rep["unstable"] = {i: what for i, what in gone(two) + gone(one) if i not in stay}


def crashed(rep: dict[str, Any], again: dict[str, Any]) -> None:
    """Падение сервера повтором не снимается: переносим его в rep из другого прогона."""
    mine = {c["id"] for c in rep["checks"] if c["status"] == "fail" and (c["id"] in SERVER or c.get("crash"))}
    bad = {c["id"]: {**c, "note": "Случилось в одном из двух прогонов."} for c in again["checks"] if (c["id"] in SERVER or c["id"] == "cli.version" and c.get("crash")) and c["status"] == "fail" and c["id"] not in mine}
    rep["checks"] = sorted([c for c in rep["checks"] if c["id"] not in bad] + list(bad.values()), key=lambda c: c["id"])


def lost_fields(old: dict[str, Any], new: dict[str, Any]) -> list[dict[str, str]]:
    """Поля, которых больше нет ни в одном ответе инструмента или которые везде пусты. Сравниваются одинаковые вызовы, удачные в обеих версиях."""
    have: dict[str, tuple[set[str], set[str]]] = {}
    for key in set(old["answers"]) & set(new["answers"]):
        x, y = old["answers"][key].get("fields"), new["answers"][key].get("fields")
        if x is not None and y is not None:  # None - ответа не было или он с ошибкой, а [] - удачный ответ без полей: поле могло переехать в него
            was, now = have.setdefault(new["answers"][key]["tool"], (set(), set()))
            was.update(x)
            now.update(y)
    out = []
    for tool, (was, now) in sorted(have.items()):
        # у опустевшего списка пропала отметка [], она и названа; во freshness - ход индексации
        now |= {g for f in now if (g := f.removesuffix(EMPTY)) + "[]" in was or "freshness." in g}
        # поле, которое и раньше везде было пустым, ничего не сообщало
        lost = {f for f in was - now if not f.endswith(EMPTY) and not any(map(SHORTAGE.search, re.split(r"[.\[]", f)))}
        # вместе с полем пропадает и всё вложенное: называем только верхнее
        out += [{"id": f"field.{tool}.{f}", "tool": tool, "field": f} for f in sorted(lost) if not any(f.startswith((p + ".", p + "[]")) for p in lost)]
    return out


def lost_rules(new: dict[str, Any], old: dict[str, Any]) -> list[str]:
    """Правило, которое в прошлой версии ловило свой пример, а теперь молчит, - это сбой, а не «нет проверки».
    Если в описании правила примера больше нет (нет и вызова), сравнивать нечего. Но когда примеры пропали
    у многих правил сразу, сменилась разметка описаний, и правила остались без проверки.
    Возвращает правила, которые остались без примера."""
    was = {c["id"] for c in old["checks"] if c["status"] == "pass" and c["id"].startswith("rule.")}
    gone = set()
    for c in new["checks"]:
        if c["status"] == "skip" and c["id"] in was:
            if c.get("call"):
                c["status"] = "fail"
            else:
                gone.add(c["id"].rsplit(".", 1)[0])
    if len(gone) > 10:
        for c in new["checks"]:
            if c["id"] == "rules.examples":
                c.update(status="fail", actual=f"в прошлой версии примеры были, а теперь пропали у правил: {len(gone)}")
    return sorted(i.removeprefix("rule.") for i in gone)


def compare(new: dict[str, Any], old: dict[str, Any]) -> dict[str, Any]:
    unchecked = lost_rules(new, old)
    a, b = {c["id"]: c for c in old["checks"]}, {c["id"]: c for c in new["checks"]}
    failed = lambda c: c and c["status"] == "fail"  # noqa: E731
    out: dict[str, Any] = {"old": old["version"], "new": new["version"],
                           "regressed": [i for i, c in b.items() if failed(c) and not blind(c) and i in a and a[i]["status"] == "pass"],
                           "appeared": [i for i, c in b.items() if failed(c) and not blind(c) and i not in a],
                           "fixed": [i for i, c in a.items() if failed(c) and not blind(c) and i in b and b[i]["status"] == "pass" and not b[i].get("flaky")]}
    schema = []
    for t in sorted(set(old["schema"]) | set(new["schema"])):
        x, y = old["schema"].get(t), new["schema"].get(t)
        if not x or not y:
            schema.append({"tool": t, "what": "новый инструмент" if y else "инструмент убран", "bad": not y})
            continue
        for p in sorted(set(x["params"]) | set(y["params"])):
            m, n = x["params"].get(p), y["params"].get(p)
            if not m or not n:
                schema.append({"tool": t, "param": p, "what": "новый параметр" if n else "параметр убран", "bad": not n or p in y["required"]})
            else:
                for key, title in (("type", "тип"), ("enum", "список значений"), ("description", "описание")):
                    if not _same_val(m[key], n[key]):
                        # раньше годилось любое значение. Если чужое отклонялось и без списка в схеме, прежние вызовы целы, пока в списке есть всё, что принималось
                        closed = key == "enum" and not m["enum"] and not picky(a, t, p)
                        lost = [v for v in m["enum"] or accepted(old, t, p) if not any(_same_val(v, e) for e in n["enum"])] if key == "enum" and n["enum"] else []
                        what = "больше не принимает: " + ", ".join(map(str, lost)) if lost else "принимает только значения из списка" if closed else f"изменилось: {title}"
                        schema.append({"tool": t, "param": p, "what": what, "bad": key == "type" or closed or bool(lost), "old": m[key], "new": n[key]})
        for p in sorted(set(x["required"]) ^ set(y["required"])):
            if p in x["params"] and p in y["params"]:
                schema.append({"tool": t, "param": p, "what": "стал обязательным" if p in y["required"] else "больше не обязателен", "bad": p in y["required"]})
        if x["description"] != y["description"]:
            schema.append({"tool": t, "what": "изменилось описание инструмента", "bad": False, "old": x["description"], "new": y["description"]})
    for s in schema:
        s["id"] = ".".join(["schema", s["tool"], *([s["param"]] if s.get("param") else [])])

    # Без инструмента или параметра, а также с новым обязательным параметром часть проверок не выполнить.
    # Причина уже названа в schema, поэтому сами проверки отдельно не перечисляем.
    whole = {s["tool"] for s in schema if s["bad"] and ("param" not in s or s["param"] in new["schema"][s["tool"]]["required"])}
    changed = {(s["tool"], s["param"]) for s in schema if s["bad"] and "param" in s}
    named = lambda c: c.get("tool") in whole or (c.get("tool"), c.get("param")) in changed  # noqa: E731
    brief = lambda c: {k: c.get(k) for k in ("id", "title", "tool", "table")}  # noqa: E731
    eased = {f"{t}.{p}.required" for t, x in old["schema"].items() if t in new["schema"] for p in x["required"] if p not in new["schema"][t]["required"]}
    # сбой самой проверки, который у прошлой версии не повторился, остался в её отчёте пройденным: такой строки у новой быть и не должно
    vanished = [brief(c) for i, c in a.items() if c["status"] == "pass" and c["cause"] != "scanner-crash" and c["area"] not in QUIET and i not in b and i not in eased and not named(c)]
    # Правила без примера не в счёт: для них своя мера в lost_rules, а названы они в out["unchecked"].
    skipped = [brief(c) for i, c in b.items() if c["status"] == "skip" and c["area"] not in (*QUIET, "rule") and a.get(i, {}).get("status") == "pass" and not named(c)]
    # от убранного правила пропадают и проверки его примеров: называем только само правило
    rules = tuple(c["id"][: -len("есть")] for c in vanished if re.fullmatch(r"rule\..+\.есть", c["id"]))
    vanished = [c for c in vanished if c["id"].endswith(".есть") or not c["id"].startswith(rules)]
    answers = []
    for key in sorted(set(old["answers"]) & set(new["answers"])):
        x, y = old["answers"][key], new["answers"][key]
        if "answer" not in x or "answer" not in y or x["answer"] == y["answer"]:
            continue
        answers.append({"tool": y["tool"], "args": y["args"], "old": x["answer"][:2500], "new": y["answer"][:2500], "stand": y["stand"], "delta": delta(x["answer"], y["answer"])})
    out.update(schema=schema, unchecked=unchecked, vanished=vanished, skipped=skipped, fields=lost_fields(old, new), answers=answers)
    return out


def delta(old: str, new: str) -> list[str]:
    x, y = old.split("\n"), new.split("\n")
    return [f"− {i}"[:220] for i in x if i.strip() and i not in set(y)][:8] + [f"+ {i}"[:220] for i in y if i.strip() and i not in set(x)][:8]


# ─────────────────────────── группы по причинам ─────────────────────────────

def groups(rep: dict[str, Any], diff: dict[str, Any] | None) -> list[dict[str, Any]]:
    reg = set(diff["regressed"]) if diff else set()
    out: dict[str, dict[str, Any]] = {}
    for c in rep["checks"]:
        if c["status"] != "fail":
            continue
        g = out.setdefault(c["cause"], {"cause": c["cause"], **cause(c["cause"]), "checks": [], "sev": "minor", "regressed": 0, "new": 0})
        if g["title"] == c["cause"]:
            g["title"] = c["title"]
        g["checks"].append(c["id"])
        g["sev"] = min(g["sev"], c["sev"], key=SEV.get)
        g["regressed"] += c["id"] in reg
        g["new"] += not c.get("known")
    return sorted(out.values(), key=lambda g: (-g["regressed"], g["kind"] != "bug", SEV[g["sev"]], -len(g["checks"])))


def summary(rep: dict[str, Any], diff: dict[str, Any] | None) -> str:
    n = {s: sum(c["status"] == s for c in rep["checks"]) for s in ("pass", "fail", "skip")}
    lines = [f"Версия {rep['version']}: проверок {len(rep['checks'])}, порядок {n['pass']}, сбои {n['fail']}, без проверки {n['skip']}. Вызовов {rep['calls']}, {rep['seconds']} с."]
    by = {c["id"]: c for c in rep["checks"]}
    verdict = rep.get("verdict") or {"down": [], "stops": {}, "accepted": {}}
    if diff:
        lines.append(f"По сравнению с {diff['old']}: отвалилось {len(diff['regressed'])}, новые сбои {len(diff['appeared'])}, исправлено {len(diff['fixed'])}, "
                     f"изменений в схеме {len(diff['schema'])}, изменившихся ответов {len(diff['answers'])}.")
        tools: dict[str, int] = {}
        for i in (i for i in diff["regressed"] if i not in SERVER):
            k = by[i].get("tool") or by[i].get("table") or by[i]["title"]
            k += " (выпуск не останавливает)" if by[i]["area"] in QUIET else ""
            tools[k] = tools.get(k, 0) + 1
        for k, v in sorted(tools.items(), key=lambda x: -x[1]):
            lines.append(f"  отвалилось  {k}: {v}")
    for i in verdict["down"]:
        lines.append(f"  сервер упал  {by[i]['title']}. {by[i].get('note', '')}".rstrip())
        lines += [f"    {x}" for x in by[i].get("actual", "")[-600:].splitlines()[-8:]]
    stop_list = list(verdict["stops"].items())
    if stop_list:
        lines.append(f"Выпуск останавливают: {len(stop_list)}. Если изменение намеренное, впишите id в accepted_changes.json.")
        lines += [f"  {i}: {why}" for i, why in stop_list[:20]] + ([f"  и ещё {len(stop_list) - 20}, все в report.json"] if len(stop_list) > 20 else [])
    lines += [f"Принято намеренно  {i}: {why}" for i, why in verdict["accepted"].items()]
    flaky = [f"{i} ({what})" for i, what in rep.get("unstable", {}).items()] + [c["id"] for c in rep["checks"] if c.get("flaky")]
    if flaky:
        lines.append(f"Нестабильно, прошли только в одном прогоне из двух: {len(flaky)}. {', '.join(flaky[:10])}" + (" …" if len(flaky) > 10 else ""))
    if diff and diff["unchecked"]:
        lines.append(f"Правила, у которых пропал пример, поэтому они больше не проверяются: {len(diff['unchecked'])}. {', '.join(diff['unchecked'][:20])}" + (" …" if len(diff["unchecked"]) > 20 else ""))
    lines += [f"Проверено не всё: {text}" for text in rep.get("gaps", ())]
    lines.append("")
    for g in groups(rep, diff):
        mark = "отвалилось" if g["regressed"] else {"crit": "ошибка!", "major": "ошибка", "minor": "мелочь"}[g["sev"]] if g["kind"] == "bug" else "улучшение"
        lines.append(f"  {mark:<11} {g['regressed'] or len(g['checks']):>3}  {g['title']}" + ("" if g["new"] else "  (уже описано)"))
    return "\n".join(lines)


# ─────────────────────────── черновики issue ────────────────────────────────

def drafts(rep: dict[str, Any], diff: dict[str, Any] | None, out: Path) -> list[Path]:
    """По файлу на причину, которой нет в known_issues.json. Готово к отправке как есть."""
    by = {c["id"]: c for c in rep["checks"]}
    reg = set(diff["regressed"]) if diff else set()
    files = []
    if out.is_dir():
        for p in out.glob("*.md"):
            p.unlink()
    for g in groups(rep, diff):
        fresh = [by[i] for i in g["checks"] if not by[i].get("known")]
        if not fresh or g["cause"].startswith(("scanner", "no-coverage")):
            continue
        fresh.sort(key=lambda c: (c["id"] not in reg, SEV[c["sev"]]))
        body = [f"# {g['title']}", "", f"**Версия:** {rep['version_line']}, {rep['platform']}.", "", g["why"], ""]
        if any(c["id"] in reg for c in fresh):
            body += [f"В {diff['old']} эти же вызовы работали верно.", ""]
        for c in fresh[:6]:
            body += [f"**{c['title']}**" + (f" (`{c['tool']}`)" if c.get("tool") else ""), ""]
            call = c.get("call") or {}
            if call.get("tool"):
                body += ["```json", json.dumps({"tool": call["tool"], "arguments": call["args"]}, ensure_ascii=False), "```", ""]
            elif call.get("code"):
                body += ["```", call["code"], "```", ""]
            if c.get("stand"):
                body += ["Запуск: " + TITLES.get(c["stand"], "база отвечает сбоем") + ".", ""]
            body += [f"Ожидается: {c['expected']}", "", "Сейчас:", "", "````", c["actual"][:700], "````", ""]
            if c.get("at"):
                body += [f"Код: `{c['at']}`", ""]
        rest = fresh[6:]
        if rest:
            body += ["То же самое:", "", *[f"- `{c.get('tool') or c.get('table') or c.get('lang') or c['title']}`" + (f", `{c['param']}`" if c.get("param") else "") for c in rest], ""]
        out.mkdir(parents=True, exist_ok=True)
        p = out / (re.sub(r"[^a-zA-Z0-9_.-]", "_", g["cause"]) + ".md")
        p.write_text("\n".join(body), encoding="utf-8")
        files.append(p)
    return files


# ─────────────────────────── HTML ───────────────────────────────────────────

def html(rep: dict[str, Any], diff: dict[str, Any] | None, out: Path) -> None:
    data = {k: rep[k] for k in ("version", "version_line", "platform", "date", "seconds", "calls", "schema", "checks")}
    st = rep["static"]
    data["static"] = {"tools": {n: {k: t[k] for k in ("handler", "chain", "tables", "params", "tests", "docs")} for n, t in st.get("tools", {}).items()}}
    data["stands"], data["faults"] = TITLES, FAULTS
    data["sources"], data["groups_of"], data["kinds"] = SOURCES, GROUPS, [[k.en, k.ru] for k in model.KINDS.values()]
    data["areas"], data["groups"], data["diff"], data["verdict"], data["unstable"] = AREAS, groups(rep, diff), diff, rep.get("verdict"), rep.get("unstable")
    data["gaps"] = rep.get("gaps", [])
    text = json.dumps(data, ensure_ascii=False, separators=(",", ":")).replace("</", "<\\/").replace("<!--", "<\\!--").replace("\u2028", "\\u2028").replace("\u2029", "\\u2029")
    page = (HERE / "template.html").read_text(encoding="utf-8")
    out.write_text(page.replace("/*DATA*/null", text), encoding="utf-8")
