"""Обещания самого сервера: схема инструмента составлена верно, ответ ей соответствует, наименьшее значение параметра разобрано,
внутренности программы не показаны, одновременные вызовы не мешают друг другу. Ожидания берутся из tools/list, а не из этого файла."""

from __future__ import annotations

from collections import Counter
import json
import operator
import re
from typing import Any
from urllib.parse import unquote

from .effects import BASE, EFFECTS, budget_refusal
from .index_checks import busy, first_diff, norm
from .lab import SHORTAGE, Answer, Lab, clean, same_json
from .units import UNITS

TYPES: dict[str, Any] = {"object": dict, "array": list, "string": str, "boolean": bool, "null": type(None), "integer": int, "number": (int, float)}
INSIDE = re.compile(r"panicked at|stack backtrace|RUST_BACKTRACE|thread '[^'\n]{1,80}'|\b(?:Option|Result)::\w+\(\)|\.rs:\d+|(?<!:/)[\\/]\w+\.rs\b")
# shortcut: у графа 4 слота чтения, и без свободного symbol_info, references и graph resolve отвечают без графа; поднять после снятия ограничения
AT_ONCE = 4
SEVERAL = ("anyOf", "oneOf", "allOf")
BOUNDS: dict[str, tuple[Any, Any]] = {
    "minimum": ((int, float), operator.ge), "maximum": ((int, float), operator.le), "exclusiveMinimum": ((int, float), operator.gt), "exclusiveMaximum": ((int, float), operator.lt),
    "minLength": (str, lambda x, n: len(x) >= n), "maxLength": (str, lambda x, n: len(x) <= n), "minItems": (list, lambda x, n: len(x) >= n), "maxItems": (list, lambda x, n: len(x) <= n),
}
# Слова схемы, которые misfit понимает до конца. not и «ровно один вариант» у oneOf сверяются, только если внутри нет других: иначе «подошло» значило бы лишь «не проверено»
EXACT = {"type", "enum", "const", *SEVERAL, "not", "$ref", "properties", "patternProperties", "additionalProperties", "required", "dependentRequired", "items", "prefixItems", *BOUNDS,
         "title", "description", "default", "examples", "format", "deprecated", "readOnly", "writeOnly", "$schema", "$defs", "definitions", "$comment"}
LIMITS = re.compile(r"limit|top|max_|depth|\w+_limit$")
TIMES = re.compile(r"\d[\d ]*(?:[.,]\d+)? ?(?:мкс|мс|сек\w*|мин\w*|с|µs|ms|sec\w*|min\w*|s)\b|\((?:мкс|мс|сек|с|µs|ms|s)\):? *\d[\d ]*(?:[.,]\d+)?|\d{1,2}:\d\d:\d\d(?:[.,]\d+)?")


def kinds(s: dict[str, Any]) -> list[str]:
    return [s["type"]] if isinstance(s.get("type"), str) else s.get("type") or []


def typed(x: Any, t: str) -> bool:
    return isinstance(x, TYPES.get(t, object)) and (t == "boolean" or not isinstance(x, bool)) or t == "integer" and isinstance(x, float) and x.is_integer()


def target(s: dict[str, Any], root: Any) -> Any:
    """Куда ведёт $ref: «#» - вся схема, «#/$defs/Имя» - место в ней, None - никуда. Адрес вне этой схемы проверить нечем, ему верим."""
    if not re.match("#(/|$)", s["$ref"]):
        return True
    at = root
    for part in s["$ref"].split("/")[1:]:
        part = unquote(part).replace("~1", "/").replace("~0", "~")
        at = at.get(part) if isinstance(at, dict) else at[int(part)] if isinstance(at, list) and part.isdigit() and int(part) < len(at) else None
    return at


def named(k: str, s: dict[str, Any]) -> list[Any]:
    """Описания поля k: своё, по образцу имени, а если их нет - общее для остальных."""
    out = [s["properties"][k]] if k in s.get("properties", {}) else []
    for mask, sub in s.get("patternProperties", {}).items():
        try:
            out += [sub] if re.search(mask, k) else []
        except re.error:  # образец написан для другого движка
            out.append(True)
    return out or [s.get("additionalProperties")]


def exact(s: Any, root: Any, deep: int = 8) -> bool:
    if not isinstance(s, dict):
        return True
    if "$ref" in s and not re.match("#(/|$)", s["$ref"]):
        return False
    subs = [v for word in ("properties", "patternProperties") for v in s.get(word, {}).values()] + [v for word in (*SEVERAL, "prefixItems") for v in s.get(word, [])] + [s[word] for word in ("not", "items", "additionalProperties") if word in s]
    return deep > 0 and s.keys() <= EXACT and all(exact(v, root, deep - 1) for v in subs + ([target(s, root)] if "$ref" in s else []))


def misfit(x: Any, s: Any, root: Any, at: str = "ответ") -> list[str]:
    """Чем значение не подходит под схему. Не сверяются слова, которых нет в EXACT: pattern, if, contains и другие."""
    if not isinstance(s, dict):
        return [f"{at}: в схеме этого нет"] if s is False else []
    want, brief = kinds(s), json.dumps(x, ensure_ascii=False)[:80]
    if want and not any(typed(x, t) for t in want):
        return [f"{at}: {brief}, а объявлено {' или '.join(want)}"]
    bad = [f"{at}: значения {brief} в схеме нет"] if "enum" in s and not any(same_json(x, v) for v in s["enum"]) or "const" in s and not same_json(x, s["const"]) else []
    bad += [f"{at}: {brief} вне объявленных границ ({word} = {s[word]})" for word, (kind, fits) in BOUNDS.items() if word in s and isinstance(x, kind) and not isinstance(x, bool) and not fits(x, s[word])]
    for sub in s.get("allOf", []) + ([target(s, root)] if "$ref" in s else []):
        bad += misfit(x, sub, root, at)
    for word in ("anyOf", "oneOf"):
        tries = [misfit(x, sub, root, at) for sub in s.get(word, [])]
        bad += min(tries, key=len) if tries and all(tries) else []
        if word == "oneOf" and tries.count([]) > 1 and all(exact(sub, root) for sub in s[word]):
            bad.append(f"{at}: подходит сразу под {tries.count([])} варианта, а должен под один")
    if "not" in s and exact(s["not"], root) and not misfit(x, s["not"], root, at):
        bad.append(f"{at}: {brief} схема исключает")
    if isinstance(x, dict):
        bad += [f"{at}.{k}: обязательного поля нет" for k in [*s.get("required", []), *(n for k, need in s.get("dependentRequired", {}).items() if k in x for n in need)] if k not in x]
        bad += [w for k, v in x.items() for sub in named(k, s) for w in misfit(v, sub, root, f"{at}.{k}")]
    elif isinstance(x, list):
        head = s.get("prefixItems", [])
        bad += [w for n, v in enumerate(x) for w in misfit(v, head[n] if n < len(head) else s.get("items"), root, at + "[]")]
    return bad


def told(k: str, s: Any, root: Any, seen: tuple[int, ...] = ()) -> bool:
    """Описано ли поле: прямо здесь, по ссылке или в одной из частей схемы."""
    if not isinstance(s, dict) or id(s) in seen:
        return s is True
    parts = [sub for word in SEVERAL for sub in s.get(word, [])] + ([target(s, root)] if "$ref" in s else [])
    return k in s.get("properties", {}) or any(isinstance(sub, dict) for sub in named(k, s)) or any(told(k, sub, root, (*seen, id(s))) for sub in parts)


def flaws(s: Any, root: Any, at: str, outer: tuple[Any, ...] = (), whole: bool = True) -> list[str]:
    """Чего в схеме быть не должно: выдуманный тип, ссылка в никуда, пустой перечень, обязательное поле без описания, негодное значение по умолчанию."""
    if not isinstance(s, dict):
        return []
    own = (*outer, s)  # вариант oneOf вправе требовать поле, описанное уровнем выше
    bad = [f"{at}: типа {t} не бывает" for t in kinds(s) if t not in TYPES] + [f"{at}: пустой перечень" for _ in [0] if s.get("enum") == []]
    if "properties" in s or whole and "object" in kinds(s):  # иначе это условие «такое поле есть», а описано оно в другом месте
        bad += [f"{at}.{k}: обязательное поле не описано" for k in s.get("required", []) if not any(told(k, x, root) for x in own)]
    if "$ref" in s and target(s, root) is None:
        return bad + [f"{at}: ссылка {s['$ref']} никуда не ведёт"]
    if "default" in s:
        bad += [f"{w} (значение по умолчанию)" for w in misfit(s["default"], s, root, at)]
    for word in ("properties", "patternProperties", "$defs", "definitions"):
        bad += [w for k, sub in s.get(word, {}).items() for w in flaws(sub, root, f"{at}.{k}", (), "ropert" in word)]
    bad += [w for sub in (s.get("items"), s.get("additionalProperties"), *s.get("prefixItems", [])) for w in flaws(sub, root, f"{at}[]")]
    return bad + [w for word in SEVERAL for sub in s.get(word, []) for w in flaws(sub, root, at, own, False)]


def still(text: str) -> str:
    return TIMES.sub("<время>", text)


def _strip(x: Any, *refs: Any) -> Any:
    """Оставить в словаре x поля данных (без SHORTAGE и hints); при непустых refs — только поля из refs."""
    if isinstance(x, dict):
        dicts = [r for r in refs if isinstance(r, dict)]
        keys = {k for d in dicts for k in d} if dicts else None
        return {k: _strip(v, *(d[k] for d in dicts if k in d)) for k, v in x.items() if (keys is None or k in keys) and not SHORTAGE.search(k) and k not in ("hint", "hints")}
    return [_strip(v) for v in x] if isinstance(x, list) else x


def _count(x: Any) -> int:
    if isinstance(x, dict):
        return sum(not re.fullmatch("[a-z0-9_]+", k) for k in x) + sum(map(_count, x.values()))
    return len(x) + sum(map(_count, x)) if isinstance(x, list) else x.count("\n") if isinstance(x, str) else 0


def exceeds(a: Answer, b: Answer, usual: Answer) -> bool:
    """Ответ a с самым малым пределом больше ответа b с малым. usual - ответ без предела: совпал с ним - значит, ноль понят как «по умолчанию».
    Пояснение к пустому ответу (поле, которого нет ни в b, ни в usual, или одна строка текста) больше его не делает."""
    ua = clean(usual.data) if usual.ok and not usual.soft and usual.data else None
    if a.data and (b.data or ua or budget_refusal(b)):
        refs = [r for r in (None if budget_refusal(b) else clean(b.data) or None, ua) if r]
        sa = _strip(clean(a.data), *refs)
        if budget_refusal(b):
            return _count(sa) > 0 or bool(ua) and still(norm(a)) == still(norm(usual))
        if b.data:
            sb = _strip(clean(b.data))
            ca, cb = _count(sa), _count(sb)
            return ca > cb or ca == cb and (len(json.dumps(sa, ensure_ascii=False).encode()) > len(json.dumps(sb, ensure_ascii=False).encode()) or usual.ok and not usual.soft and still(norm(a)) == still(norm(usual)) and still(norm(b)) != still(norm(usual)) and sa != sb)
        if _count(sa) > 0:
            return True
    lines = lambda x: [s for s in still(x.text).splitlines() if s.strip()]  # noqa: E731
    la, lu = lines(a), lines(usual) if usual.ok and not usual.soft else []
    if budget_refusal(b):
        return len(la) > 1 or bool(la) and any(s in lu for s in la) or usual.ok and not usual.soft and still(norm(a)) == still(norm(usual))
    lb = lines(b)
    if lu and sum((Counter(la) & Counter(lu)).values()) > sum((Counter(lb) & Counter(lu)).values()):
        return True
    if len(la) > max(len(lb), 1):
        return True
    new, old = ([s for s in one if s not in other] for one, other in ((la, lb), (lb, la)))
    return len(still(a.text).encode()) > len(still(b.text).encode()) and (len(new) > 1 or any(x.startswith(y[:20]) for x in new for y in old))  # та же строка, но длиннее, - не пояснение


def numbers(lab: Lab) -> None:
    """Числа меньше объявленного minimum отклоняются, а самый малый предел не даёт ответа больше, чем малый: ноль - это не «без предела» и не «по умолчанию»."""
    small = {(e.tool, e.param): e for e in EFFECTS if LIMITS.match(e.param)}
    for unit, (stand, args, _) in BASE.items():
        for p, s in lab.params(unit).items() if lab.has(unit) else ():
            if "integer" not in kinds(s):
                continue
            e, low = small.get((unit, p)), s.get("minimum", 0)
            on, rest = (e.stand, e.rest) if e else (stand, args)
            a = lab.call(on, unit, {**rest, p: low - 1})
            lab.add(f"{unit}.{p}.below", f"{p}: число меньше minimum отклонено", "minimum" not in s or a.refuses(), tool=unit, param=p, area="param", cause="bad-value", call=a, expected=f"отказ: в схеме minimum = {low}")
            if LIMITS.match(p):  # у предела, которого в EFFECTS ещё нет, сравниваются два самых малых значения
                more = e.value if e else low + 1
                a, b = lab.call(on, unit, {**rest, p: low}), lab.call(on, unit, {**rest, p: more})
                lab.add(f"{unit}.{p}.least", f"{p} = {low}: ответ не больше, чем при {more}", a.refuses() or bool(a.soft) or a.ok and not exceeds(a, b, lab.call(on, unit, rest)), tool=unit, param=p, area="param", sev="minor", cause="least-ignored", call=a,
                        expected=f"отказ либо не больше, чем с {p} = {more}: {b.short(300)}")


def promises(lab: Lab) -> None:
    """Схемы из tools/list, ответы на все уже сделанные вызовы и внутренности программы в них."""
    wrong: dict[str, list[str]] = {}
    for tools in lab.tools.values():
        for name, t in tools.items():
            for key, title in (("inputSchema", "параметры"), ("outputSchema", "ответ")):
                s = t.get(key) or {}
                wrong.setdefault(name, []).extend(flaws(s, s, title))
    for name, bad in wrong.items():
        lab.add(f"{name}.schema", "Схема инструмента составлена верно", not bad, tool=next((u for u in UNITS if UNITS[u][0] == name), name), area="tool", cause="schema-broken", expected="типы существуют, обязательное описано, ссылки ведут к описаниям", actual="\n".join(bad[:12]))
    odd: dict[str, tuple[Answer, list[str]] | None] = {}
    shown: tuple[str | None, Any, str, str] | None = None
    for a in list(lab.calls.values()):
        s = (lab.tools.get(a.stand) or lab.tools.get("dump", {})).get(UNITS.get(a.tool, (a.tool,))[0], {}).get("outputSchema")
        if a.ok and not odd.setdefault(a.tool, None):
            bad = (misfit(a.sc, s, s) if a.sc is not None else ["structuredContent нет"]) if s else []
            odd[a.tool] = (a, bad) if bad else None
    for a in [*lab.calls.values(), *lab.seen]:
        if not shown and (hit := INSIDE.search(a.full())):
            shown = (a.tool, a, hit[0], a.short())
    for unit, x in odd.items():
        lab.add(f"{unit}.output", "Ответ соответствует outputSchema, если она объявлена", not x, tool=unit, area="answer", cause="output-schema", call=x and x[0], expected="поля и типы из outputSchema", actual="\n".join(x[1][:12]) if x else "")
    lab.add("refusal.trace", "Ответы не показывают внутренности программы", not shown, tool=shown[0] if shown else None, cause="trace-shown", call=shown[1] if shown else None, expected="текст для пользователя, без паники, стека и путей исходников", actual=f"{shown[2]} в ответе: {shown[3]}" if shown else "")


def parallel(lab: Lab) -> None:
    """Уже сделанные вызовы ещё раз, но пачками одновременно: ответ обязан быть таким же, как у одиночного. Честное «занят, повторите» - не расхождение."""
    if lab.fallen:
        return
    # волатильные поля времени не сверяются; поля конверта из clean() (reload/stale/providers и др.) тоже не должны пропадать
    same = lambda one, many: still(norm(one)) == still(norm(many)) and clean(one.data).keys() <= clean(many.data).keys()  # noqa: E731
    later = lambda a: busy(a) or (not a.ok or bool(a.soft)) and bool(re.search("retry|busy|not_ready|повтори|занят", a.full(), re.I))  # noqa: E731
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
                lab.seen.append(b)
                if not later(b) and not same(a, b):  # возможно, сам ответ с тех пор стал другим: спрашиваем ещё раз, уже по одному
                    c = Answer(stand, a.tool, a.args, lab.stands[stand].call(UNITS.get(a.tool, (a.tool,))[0], a.args), [])
                    lab.seen.append(c)
                    if not c.ok and not later(c):
                        odd.setdefault(a.tool, (b, f"сервер не ответил: в пачке {b.kind}, по одному {c.kind}"))
                    elif c.ok and not busy(c) and not same(c, b):
                        odd.setdefault(a.tool, (b, first_diff(still(c.norm()), still(b.norm()), "по одному", "одновременно")))
    for unit in per:
        x = odd.get(unit)
        lab.add(f"{unit}.parallel", "Несколько вызовов сразу: ответ тот же, что у одного", not x, tool=unit, area="tool", cause="parallel-differs", call=x and x[0], expected="ответы совпадают", actual=f"{x[0].short(300)}\n\n{x[1]}" if x else "")
