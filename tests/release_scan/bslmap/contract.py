"""Обещания самого сервера: схема инструмента составлена верно, ответ ей соответствует, наименьшее значение параметра разобрано,
внутренности программы не показаны, одновременные вызовы не мешают друг другу. Ожидания берутся из tools/list, а не из этого файла."""

from __future__ import annotations

import json
import re
from typing import Any

from .effects import BASE, EFFECTS, budget_refusal, size
from .index_checks import busy, first_diff, norm
from .lab import Answer, Lab, clean
from .units import UNITS

TYPES: dict[str, Any] = {"object": dict, "array": list, "string": str, "boolean": bool, "null": type(None), "integer": int, "number": (int, float)}
INSIDE = re.compile(r"panicked at|stack backtrace|RUST_BACKTRACE|thread '[^'\n]{1,80}'|\b(?:Option|Result)::\w+\(\)|\.rs:\d+")
AT_ONCE = 4  # столько вызовов уходит сразу: у графа четыре места для чтения, пятому он отвечает loading (#1262)
SEVERAL = ("anyOf", "oneOf", "allOf")


def kinds(s: dict[str, Any]) -> list[str]:
    return [s["type"]] if isinstance(s.get("type"), str) else s.get("type") or []


def target(s: dict[str, Any], defs: dict[str, Any]) -> Any:
    return defs.get(s["$ref"].rsplit("/", 1)[-1])


def misfit(x: Any, s: Any, defs: dict[str, Any], at: str = "ответ") -> list[str]:
    """Чем значение не подходит под схему. Слова not и pattern и то, что вариант oneOf ровно один, не сверяются: остановить выпуск из-за этого они не могут."""
    if not isinstance(s, dict):
        return [f"{at}: в схеме этого нет"] if s is False else []
    want = kinds(s)
    if want and not any(isinstance(x, TYPES.get(t, object)) and (t == "boolean" or not isinstance(x, bool)) for t in want):
        return [f"{at}: {json.dumps(x, ensure_ascii=False)[:80]}, а объявлено {' или '.join(want)}"]
    bad = [f"{at}: значения {json.dumps(x, ensure_ascii=False)[:80]} в схеме нет"] if "enum" in s and x not in s["enum"] or "const" in s and x != s["const"] else []
    for sub in s.get("allOf", []) + ([target(s, defs)] if "$ref" in s else []):
        bad += misfit(x, sub, defs, at)
    for word in ("anyOf", "oneOf"):
        tries = [misfit(x, sub, defs, at) for sub in s.get(word, [])]
        bad += min(tries, key=len) if tries and all(tries) else []
    if isinstance(x, dict):
        own = s.get("properties", {})
        bad += [f"{at}.{k}: обязательного поля нет" for k in s.get("required", []) if k not in x]
        bad += [w for k, v in x.items() for w in misfit(v, own.get(k, s.get("additionalProperties")), defs, f"{at}.{k}")]
    elif isinstance(x, list):
        bad += [w for v in x for w in misfit(v, s.get("items"), defs, at + "[]")]
    elif isinstance(x, (int, float)) and not s.get("minimum", x) <= x <= s.get("maximum", x):
        bad.append(f"{at}: {x} вне объявленных границ")
    return bad


def flaws(s: Any, defs: dict[str, Any], at: str, outer: frozenset = frozenset()) -> list[str]:
    """Чего в схеме быть не должно: выдуманный тип, ссылка в никуда, пустой перечень, обязательное поле без описания, негодное значение по умолчанию."""
    if not isinstance(s, dict):
        return []
    own = outer | set(s.get("properties", {}))  # вариант oneOf вправе требовать поле, описанное уровнем выше
    bad = [f"{at}: типа {t} не бывает" for t in kinds(s) if t not in TYPES] + [f"{at}: пустой перечень" for _ in [0] if s.get("enum") == []]
    if "properties" in s or "object" in kinds(s):  # иначе это условие «такое поле есть», а описано оно в другом месте
        bad += [f"{at}.{k}: обязательное поле не описано" for k in s.get("required", []) if k not in own]
    if "$ref" in s and target(s, defs) is None:
        return bad + [f"{at}: ссылка {s['$ref']} никуда не ведёт"]
    if "default" in s:
        bad += [f"{w} (значение по умолчанию)" for w in misfit(s["default"], s, defs, at)]
    for word in ("properties", "$defs"):
        bad += [w for k, sub in s.get(word, {}).items() for w in flaws(sub, defs, f"{at}.{k}")]
    bad += [w for word in ("items", "additionalProperties") for w in flaws(s.get(word), defs, f"{at}[]")]
    return bad + [w for word in SEVERAL for sub in s.get(word, []) for w in flaws(sub, defs, at, own)]


def numbers(lab: Lab) -> None:
    """Числа меньше объявленного minimum отклоняются, а самый малый предел не даёт ответа больше, чем малый: ноль - это не «без предела» и не «по умолчанию»."""
    small = {(e.tool, e.param): e for e in EFFECTS if re.match(r"limit|top|max_|depth", e.param)}
    for unit, (stand, args, _) in BASE.items():
        for p, s in lab.params(unit).items() if lab.has(unit) else ():
            if "integer" not in kinds(s):
                continue
            e, low = small.get((unit, p)), s.get("minimum", 0)
            on, rest = (e.stand, e.rest) if e else (stand, args)
            a = lab.call(on, unit, {**rest, p: low - 1})
            lab.add(f"{unit}.{p}.below", f"{p}: число меньше minimum отклонено", "minimum" not in s or a.refuses(), tool=unit, param=p, area="param", cause="bad-value", call=a, expected=f"отказ: в схеме minimum = {low}")
            if e:
                a, b = lab.call(on, unit, {**rest, p: low}), lab.call(on, unit, {**rest, p: e.value})
                lab.add(f"{unit}.{p}.least", f"{p} = {low}: ответ не больше, чем при {e.value}", a.refuses() or bool(a.soft) or a.ok and (size(a) <= size(b) or budget_refusal(b)), tool=unit, param=p, area="param", sev="minor", cause="least-ignored", call=a,
                        expected=f"отказ либо не больше, чем с {p} = {e.value}: {b.short(300)}")


def promises(lab: Lab) -> None:
    """Схемы из tools/list, ответы на все уже сделанные вызовы и внутренности программы в них."""
    wrong: dict[str, list[str]] = {}
    for tools in lab.tools.values():
        for name, t in tools.items():
            for key, title in (("inputSchema", "параметры"), ("outputSchema", "ответ")):
                s = t.get(key) or {}
                wrong.setdefault(name, []).extend(flaws(s, s.get("$defs", {}), title))
    for name, bad in wrong.items():
        lab.add(f"{name}.schema", "Схема инструмента составлена верно", not bad, tool=next((u for u in UNITS if UNITS[u][0] == name), name), area="tool", cause="schema-broken", expected="типы существуют, обязательное описано, ссылки ведут к описаниям", actual="\n".join(bad[:12]))
    odd: dict[str, tuple[Answer, list[str]] | None] = {}
    shown = None
    for a in list(lab.calls.values()):
        shown = shown or INSIDE.search(a.full()) and a
        s = lab.tools.get(a.stand, {}).get(UNITS.get(a.tool, (a.tool,))[0], {}).get("outputSchema")
        if a.ok and not odd.setdefault(a.tool, None):
            bad = (misfit(a.sc, s, s.get("$defs", {})) if a.sc is not None else ["structuredContent нет"]) if s else []
            odd[a.tool] = (a, bad) if bad else None
    for unit, x in odd.items():
        lab.add(f"{unit}.output", "Ответ соответствует outputSchema, если она объявлена", not x, tool=unit, area="answer", cause="output-schema", call=x and x[0], expected="поля и типы из outputSchema", actual="\n".join(x[1][:12]) if x else "")
    lab.add("refusal.trace", "Ответы не показывают внутренности программы", not shown, tool=shown.tool if shown else None, cause="trace-shown", call=shown, expected="текст для пользователя, без паники, стека и путей исходников", actual=f"{INSIDE.search(shown.full())[0]} в ответе: {shown.short()}" if shown else "")


def parallel(lab: Lab) -> None:
    """Уже сделанные вызовы ещё раз, но пачками одновременно: ответ обязан быть таким же, как у одиночного. Честное «занят, повторите» - не расхождение."""
    if lab.fallen:
        return
    same = lambda x, y: norm(x) == norm(y) and clean(x.data).keys() == clean(y.data).keys()  # noqa: E731 - у незнакомого поля значение не сверяется: в нём может быть время
    per: dict[str, list[Answer]] = {}
    for a in list(lab.calls.values()):
        if a.ok and not a.soft and a.args is not None and a.stand in ("dump", "ext", "ref", "live") and not a.tool.endswith(" status") and not busy(a) and len(per.setdefault(a.tool, [])) < 3:
            per[a.tool].append(a)
    odd: dict[str, tuple[Answer, str]] = {}
    for stand in lab.stands:
        ask = [a for some in per.values() for a in some if a.stand == stand]
        for n in range(0, len(ask), AT_ONCE):
            some = ask[n:n + AT_ONCE]
            for a, raw in zip(some, lab.stands[stand].burst([(UNITS.get(a.tool, (a.tool,))[0], a.args) for a in some])):
                b = Answer(stand, a.tool, a.args, raw, [])
                if not busy(b) and not same(a, b):  # возможно, сам ответ с тех пор стал другим: спрашиваем ещё раз, уже по одному
                    c = Answer(stand, a.tool, a.args, lab.stands[stand].call(UNITS.get(a.tool, (a.tool,))[0], a.args), [])
                    if c.ok and not busy(c) and not same(b, c):
                        odd.setdefault(a.tool, (b, first_diff(c.norm(), b.norm(), "по одному", "одновременно")))
    for unit in per:
        x = odd.get(unit)
        lab.add(f"{unit}.parallel", "Несколько вызовов сразу: ответ тот же, что у одного", not x, tool=unit, area="tool", cause="parallel-differs", call=x and x[0], expected="ответы совпадают", actual=f"{x[0].short(300)}\n\n{x[1]}" if x else "")
