"""Проверки инструментов: опорный ответ, каждый параметр, отказы и содержание ответов."""

from __future__ import annotations

import json
import re
import traceback
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from . import effects as fx, model as m, rows
from .bsltext import methods, regions
from .effects import BASE, EFFECTS, ORDER, PRICE, SELECT, cands, codes, edges, flat, hits, ids, refs
from .fake1c import FAULTS, PASSWORD
from .lab import Answer, Lab
from .server import Down
from .units import ACTIONS, UNITS

X, F, G, S, D = "Метаданные XML", "Формы и макеты", "Граф bsl-graph.db", "Поиск bsl-search.db", "Каталог платформы"
BOGUS = "НетТакогоИмени"


def run(lab: Lab) -> None:
    for unit in BASE:
        guard(lab, base, unit)
    steps = [no_keys, negative, params, kinds, objects, forms, calls, maps, search, addresses, platform, snippets, queries, live, faults, extension, odd]
    with ThreadPoolExecutor(6) as pool:
        for job in [pool.submit(guard, lab, s) for s in steps]:
            job.result()


def guard(lab: Lab, step: Any, *args: Any, area: str = "tool") -> None:
    """Сбой самой проверки не должен останавливать прогон: он попадает в отчёт. Если в прошлой версии
    его не было, изменилась форма ответа, и выпуск останавливается. area="source" на выпуск не влияет."""
    try:
        step(lab, *args)
    except Down as exc:
        lab.fallen.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        where = traceback.extract_tb(exc.__traceback__)[-1]
        lab.add(f"scanner.crash.{step.__name__}.{where.name}.{where.lineno}", "Сбой проверки сканера", False, area=area, sev="major", cause="scanner-crash", expected="проверка выполняется",
                actual=f"{type(exc).__name__}: {exc} ({Path(where.filename).name}:{where.lineno})")


def base(lab: Lab, unit: str) -> None:
    stand, args, word = BASE[unit]
    lab.add(f"{unit}.exists", "Инструмент есть", lab.has(unit), tool=unit, area="tool", sev="crit", cause="tool-missing", expected="действие есть в tools/list",
            actual="в этой версии его нет. Если он убран намеренно, уберите его из BASE и строк P(…) в bslmap/effects.py")
    if not lab.has(unit):
        return
    a = lab.call(stand, unit, args, keep=True)
    sent = args.get("code") or args.get("query") if stand == "live" else None
    good = a.ok and a.soft in ("", "valid") and word in a.full() and (not sent or sent in (a.body or {}).values())
    lab.add(f"{unit}.answers", "Опорный вызов отвечает", good, tool=unit, area="tool", sev="crit", cause="answer-error", call=a, expected=f"ответ без ошибки, в нём есть «{word}»")


def no_keys(lab: Lab) -> None:
    a = lab.call("ref", "its_help", {"question": "Что такое регистр?"})
    lab.add("its_help.no_token", "Без ключа Напарника сказано, где его взять", a.refuses("NAPARNIK_TOKEN"), tool="its_help", area="answer", cause="refusal-silent", call=a, expected="отказ с именем NAPARNIK_TOKEN")
    a = lab.call("ref", "search search_docs", {"query": "СтрНайти"})
    lab.add("search search_docs.no_embedding", "Без эмбеддингов сказано, что настроить", a.refuses("EMBEDDING_URL"), tool="search search_docs", cause="refusal-silent", call=a, expected="отказ с именем EMBEDDING_URL")


def params(lab: Lab) -> None:
    for e in EFFECTS:
        if not lab.has(e.tool, e.param):
            continue
        a = lab.call(e.stand, e.tool, {**e.rest, e.param: fx.value(lab, e)}, keep=True)
        b = None if e.param in lab.required(e.tool) else lab.call(e.stand, e.tool, e.rest)
        try:
            ok = a.kind not in ("dead", "timeout") and (a.ok and not a.soft or e.allow_refusal) and bool(e.test(a, b))
        except Exception:  # noqa: BLE001 - ответ не той формы, что ожидалась
            ok = False
        lab.add(f"{e.tool}.{e.param}.effect", f"{e.param} действует", ok, tool=e.tool, param=e.param, area="param", sev=e.sev, cause="param-no-effect", call=a, expected=e.want)


def unchecked(lab: Lab) -> None:
    """Общие проверки по итогам всех вызовов: непроверенные параметры и имена инструментов в отказах."""
    if lab.fallen:  # после падения не выполнилось почти всё: проверки параметров есть, до них не дошло
        return
    seen = {c["id"] for c in lab.checks}
    abroad = {"its_help": "нужен ключ 1С:Напарник", "search search_docs": "нужна служба эмбеддингов"}
    for unit, sch in lab.schema.items():
        for p in sch["params"]:
            if f"{unit}.{p}.effect" not in seen:
                note = abroad.get(unit, "добавьте строку в effects.py")
                lab.add(f"{unit}.{p}.effect", f"{p}: проверки нет", None, tool=unit, param=p, area="param", cause="no-check", note=note)
    names = set(lab.served) | {"status"}
    stray: dict[str, Answer] = {}
    for a in list(lab.calls.values()):
        if a.kind in ("refusal", "protocol"):
            for w in re.findall(r"\b(?:get|find|list|search|check|run)_[a-z_]+\b", a.text):
                if w not in names and not any(w in acts for acts in ACTIONS.values()) and w not in str(lab.served):
                    stray.setdefault(w, a)
    lab.add("refusal.names", "Отказы советуют только существующие инструменты", not stray, cause="stale-name", tool=next(iter(stray.values())).tool if stray else None, call=next(iter(stray.values())) if stray else None, expected="имена из tools/list", actual="; ".join(f"{w}: {a.short(200)}" for w, a in stray.items()))


# ─────────────────────────── отказы ─────────────────────────────────────────

BAD_VALUES: list[tuple[str, str, Any, dict]] = [
    ("graph neighbors", "dir", "боком", {"id": PRICE}), ("graph neighbors", "edge_kinds", ["нет_такой"], {"id": PRICE}), ("graph neighbors", "provenance", ["нет_такой"], {"id": PRICE}), ("graph callers", "provenance", ["нет_такой"], {"id": PRICE}),
    ("graph callees", "provenance", ["нет_такой"], {"id": "method/common/Запуск/ДваРаза"}), ("graph callers", "edge_kinds", ["нет_такой"], {"id": PRICE}), ("graph node", "detail", "нет_такой", {"id": PRICE}), ("outline", "mode", "нет_такой", fx.PRICES),
    ("symbol_info", "include", ["нет_такой"], {"symbol": "Цены.Пересчитать"}), ("symbol_info", "locale", "нет_такой", {"symbol": "СтрНайти"}), ("symbol_info", "member_kind", "нет_такой", {"symbol": "Справочник.Договоры"}),
    ("references", "kinds", ["нет_такой"], {"symbol": "Цены.Пересчитать"}), ("diagnostics file", "min_severity", "нет_такой", fx.MOD), ("diagnostics file", "codes", ["нет_такой"], fx.MOD), ("diagnostics file", "detail", "нет_такой", fx.MOD),
    ("diagnostics snippet", "codes", ["нет_такой"], {"code": "А = А;"}), ("diagnostics snippet", "environment", "нет_такой", {"code": "А = А;"}), ("diagnostics snippet", "code_kind", "нет_такой", {"code": "А = А;"}),
    ("diagnostics catalog", "codes", ["нет_такой"], {}), ("diagnostics catalog", "locale", "нет_такой", {}), ("search list_platform", "kind", "нет_такой", {}), ("metadata tree", "mode", "нет_такой", {}), ("metadata tree", "filter", "нет_такой", {}),
    ("metadata object", "object_type", "нет_такой", {"object_name": "Склады"}), ("metadata object", "object_name", BOGUS, {"object_type": "Справочник"}), ("metadata form", "object_name", BOGUS, {"object_type": "Справочник"}),
    ("metadata template", "object_name", BOGUS, {"object_type": "Отчет"}), ("metadata form", "form_name", BOGUS, ORDER), ("metadata template", "template_name", BOGUS, {"object_type": "Отчет", "object_name": "АнализПродаж"}),
    ("outline", "path", "CommonModules/НетТакого/Ext/Module.bsl", {"root_id": ""}), ("diagnostics file", "path", "CommonModules/НетТакого/Ext/Module.bsl", {"root_id": ""}), ("graph node", "id", "method/common/Цены/" + BOGUS, {}),
    ("graph callers", "id", "method/common/Цены/" + BOGUS, {}), ("graph source", "ids", ["method/common/Цены/" + BOGUS], {}), ("symbol_info", "symbol", BOGUS, {}), ("references", "symbol", BOGUS, {}), ("syntax_help", "name", BOGUS, {}),
    ("outline", "root_id", "нет_такой", {"path": fx.PRICES["path"]}), ("symbol_info", "root_id", "нет_такой", {"path": fx.PRICES["path"], "line": 10}), ("diagnostics file", "root_id", "нет_такой", {"path": fx.PRICES["path"]}),
    ("references", "area_root_id", "нет_такой", {"symbol": "Цены.Пересчитать"}), ("references", "anchor_root_id", "нет_такой", {"symbol": "Цены.Пересчитать"}), ("query validate", "root_id", "нет_такой", {"query": SELECT}), ("query validate", "connection", "нет_такой", {"query": SELECT}),
    ("diagnostics file", "range_end", 0, {**fx.MOD, "range_start": 10}),
]
NO_LEVEL = "Критично"  # такого уровня в журнале 1С нет


def told(a: Answer, value: Any) -> bool:
    """Отказ либо ответ, где неверное значение названо."""
    v = value[0] if isinstance(value, list) else str(value)
    if a.kind in ("refusal", "protocol") or a.soft:
        return True
    d = dict(a.data)
    shown = json.dumps({k: x for k, x in d.items() if k not in ("symbol", "query")}, ensure_ascii=False) if d else a.text
    return v in shown and any(w in shown for w in ("unknown", "не найден", "not_found", "Неизвест", "error"))


def negative(lab: Lab) -> None:
    for unit, (stand, args, _) in BASE.items():
        if not lab.has(unit):
            continue
        if unit not in ("search status", "graph status", "metadata status", "diagnostics status"):
            a = lab.call(stand, unit, {**args, "проба_параметр": 1})
            lab.add(f"{unit}.unknown_param", "О лишнем параметре сказано", "проба_параметр" in a.text, tool=unit, area="param", cause="extra-param", call=a, expected="ошибка, где назван проба_параметр")
        for p in lab.required(unit):
            a = lab.call(stand, unit, {k: v for k, v in args.items() if k != p})
            lab.add(f"{unit}.{p}.required", f"Без {p} сказано, чего не хватает", a.refuses(p), tool=unit, param=p, area="param", cause="refusal-silent", call=a, expected=f"отказ, где назван {p}")
        for p, s in lab.params(unit).items():
            if "integer" in str(s.get("type")) and unit != "debug":
                a = lab.call(stand, unit, {**args, p: "много"})
                lab.add(f"{unit}.{p}.type", f"{p}: строка вместо числа отклонена", a.refuses() and lab.stands[stand].alive, tool=unit, param=p, area="param", cause="bad-value", call=a, expected="отказ, сервер жив")
    for unit, p, bad, rest in BAD_VALUES:
        if lab.has(unit, p):
            a = lab.call("dump", unit, {**rest, p: bad})
            lab.add(f"{unit}.{p}.bad_value", f"{p}: о неверном значении сказано", told(a, bad), tool=unit, param=p, area="param", cause="bad-value", call=a, expected=f"отказ или пометка, где названо {bad}")
            if p in ("form_name", "template_name", "object_name"):
                lab.add(f"{unit}.{p}.bad_value.text", f"{p}: в ответе названо искомое имя", BOGUS in a.full(), tool=unit, param=p, sev="minor", cause="refusal-vague", call=a, expected=f"ответ называет {BOGUS}")
    def raw_call(tool: str, args: Any) -> dict[str, Any]:
        r = lab.stands["dump"].call(tool, args)
        lab.seen.append(Answer("dump", tool, args, r, []))
        return r

    for tool, acts in ACTIONS.items():
        raw = raw_call(tool, {"action": "нет_такого", **({"code": "1"} if tool == "execute" else {"query": "1"} if tool == "search" else {})})
        ok = raw["kind"] in ("refusal", "protocol") and sum(x in raw["text"] for x in acts) >= len(acts) - 1
        lab.add(f"{tool}.unknown_action", "Неизвестное действие: перечислены допустимые", ok, tool=next(u for u in UNITS if UNITS[u][0] == tool), param="action", area="param", cause="bad-value", call={"tool": tool, "args": {"action": "нет_такого"}}, expected="отказ со списком действий", actual=raw["text"][:900])
        raw = raw_call(tool, None)
        lab.add(f"{tool}.no_arguments", "Вызов без arguments понятен", raw["kind"] in ("refusal", "protocol") and "action" in raw["text"], tool=next(u for u in UNITS if UNITS[u][0] == tool), area="param", cause="refusal-silent", call={"tool": tool, "args": None}, expected="отказ, где назван action", actual=raw["text"][:900])
    raw = raw_call("нет_такого_инструмента", {})
    lab.add("server.unknown_tool", "Неизвестный инструмент: отказ, сервер жив", raw["kind"] == "protocol" and lab.stands["dump"].alive, area="tool", cause="bad-value", call={"tool": "нет_такого_инструмента", "args": {}}, expected="ошибка протокола", actual=raw["text"])


# ─────────────────────────── метаданные ──────────────────────────────────────

NESTED = [s for top in m.SUBSYSTEMS for s in [top, *top[3], *[g for k in top[3] for g in k[3]]]]


def model_names(kind: str) -> list[str]:
    return [s[0] for s in NESTED] if kind == "Subsystem" else [o.name for o in m.OBJECTS if o.kind == kind]


def kinds(lab: Lab) -> None:
    whole = lab.call("dump", "metadata tree", {})
    total = re.search(r"Всего объектов: (\d+)", whole.text)
    count = sum(len(model_names(k)) for k in m.KINDS)
    lab.add("metadata tree.total", "Число объектов верное", bool(total) and int(total[1]) == count, tool="metadata tree", table=X, cause="tree-kinds", call=whole, expected=f"{count} объектов {len(m.KINDS)} видов либо пометка, какие виды не показаны")
    for en, k in m.KINDS.items():
        names = model_names(en)
        a = lab.call("dump", "metadata tree", {"filter": k.ru, "max_output_tokens": 50000})
        bad = rows.strict(a)
        lab.add(f"kind.{en}.дерево", f"{k.ru}: в дереве ровно эти объекты", a.ok and not bad, tool="metadata tree", param="filter", table=X, lang=k.ru, cause="tree-kinds", call=a, expected=", ".join(names), actual="\n".join(bad[:12]) + "\n\n" + a.short() if bad else "")
        a = lab.call("dump", "metadata object", {"object_type": k.ru, "object_name": names[0], "max_output_tokens": 50000})
        named = "не поддерживается" in a.text and "Виды с карточкой" in a.text
        lab.add(f"kind.{en}.карточка", f"{k.ru}: карточка объекта", (a.ok and names[0] in a.text.split("\n")[0]) or named, tool="metadata object", param="object_type", table=X, lang=k.ru, sev="major" if en in ("Constant", "CommonModule") else "minor", cause="card-kinds", call=a,
                expected="карточка либо прямое «карточка этого вида не поддерживается»")
        a = lab.call("dump", "symbol_info", {"symbol": f"{k.ru}.{names[0]}"})
        lab.add(f"kind.{en}.символ", f"{k.ru}: symbol_info по полному имени", names[0] in json.dumps([a.data.get("container"), a.data.get("definitions")] if a.data.get("status") == "ok" else cands(a), ensure_ascii=False), tool="symbol_info", param="symbol", table=X, lang=k.ru, sev="minor", cause="symbol-kinds", call=a, expected=f"карточка {k.ru}.{names[0]} или кандидат с этим именем")
        a = lab.call("dump", "graph resolve", {"query": names[0], "top": 200})
        want = [c for c in cands(a) if str(c.get("id") or "").startswith((f"mdo/{en}/", "module/common/")) or (c.get("address", {}).get("symbol") or "").startswith((k.ru + ".", names[0]))]
        lab.add(f"kind.{en}.словарь", f"{k.ru}: имя находит graph resolve", bool(want), tool="graph resolve", param="query", table=G, lang=k.ru, sev="minor", cause="symbol-kinds", call=a, expected=f"кандидат {k.ru}.{names[0]}")
        forms = [f for o in m.OBJECTS if o.kind == en and o.name == names[0] for f in o.forms if f]
        if forms:
            a = lab.call("dump", "metadata form", {"object_type": k.ru, "object_name": names[0]})
            lab.add(f"kind.{en}.формы", f"{k.ru}: список форм", all(f in a.text for f in forms), tool="metadata form", param="object_type", table=F, lang=k.ru, cause="form-kinds", call=a, expected=", ".join(forms))


def objects(lab: Lab) -> None:
    card = lambda kind, name, stand="dump", **kw: lab.call(stand, "metadata object", {"object_type": m.KINDS[kind].ru, "object_name": name, "max_output_tokens": 50000, **kw}, keep=True)  # noqa: E731
    kw: dict[str, Any] = {"tool": "metadata object", "table": X, "cause": "card-content"}
    for o in m.OBJECTS:
        parts = [("Attribute", o.attrs), ("Dimension", o.dims), ("Resource", o.res)]
        if not any(r for _, r in parts) and not o.tabs and not o.values:
            continue
        a = card(o.kind, o.name)
        text = a.text
        bad = rows.strict(a)
        lab.add(f"card.{o.kind}.{o.name}", f"{o.ru}: реквизиты и типы", a.ok and o.ru in text and not bad, call=a, expected="ровно те реквизиты, измерения, ресурсы, части и значения, что в XML, с типами", actual="\n".join(bad[:12]) + "\n\n" + a.short() if bad else "", **kw)
        syn = [s for _, r in parts for n, s, t in r if s != n] + ([o.syn] if o.syn != o.name else [])
        if syn:
            lab.add(f"card.{o.kind}.{o.name}.синонимы", f"{o.ru}: синонимы", all(s in text for s in syn), call=a, expected=", ".join(syn), **{**kw, "cause": "synonym-lost"})
    a = card("Constant", "ОсновнойСклад")
    lab.add("card.constant.type", "У константы показан тип значения", "Справочник.Склады" in a.full(), call=a, expected="тип Справочник.Склады", **{**kw, "cause": "constant-type"})
    a = lab.call("dump", "symbol_info", {"symbol": "Константа.ОсновнойСклад"})
    lab.add("symbol.constant.type", "symbol_info называет тип константы", "Справочник.Склады" in a.full(), tool="symbol_info", table=X, cause="constant-type", call=a, expected="тип Справочник.Склады")
    a = card("Document", "ЗаказПокупателя")
    lab.add("card.document.standard", "У документа есть стандартные реквизиты", "Документ.ЗаказПокупателя" in a.text and all(f"| {n} |" in a.text for n in ("Ссылка", "Номер", "Дата", "Проведен", "ПометкаУдаления")), call=a, expected="Ссылка, Номер, Дата, Проведен, ПометкаУдаления", **kw)
    lab.add("card.document.posting", "Видно, проводится ли документ", '"posting"' in a.full() or "Проведение" in a.text, call=a, expected="posting: Allow", sev="minor", **{**kw, "cause": "card-property"})
    a = card("InformationRegister", "ЦеныНоменклатуры")
    lab.add("card.register.properties", "Периодичность и режим записи регистра", "Day" in a.full() and "Independent" in a.full(), call=a, expected="Day и Independent", **kw)
    a = card("Role", "Менеджер")
    lab.add("card.role", "Права роли и условие RLS", all(w in a.full() for w in ("Document.ЗаказПокупателя", "Read", "Delete", "ГДЕ Срочный")), call=a, expected="права Read и Delete, условие «ГДЕ Срочный»", **{**kw, "table": F})
    a = card("ExchangePlan", "Филиалы")
    lab.add("card.exchange_plan", "Состав плана обмена", all(w in a.full() for w in ("Catalog.Контрагенты", "Allow", "Deny")), call=a, expected="объекты и режим авторегистрации", **{**kw, "table": F})
    extra = rows.EXTRA["ExchangePlan"]
    shown = [n for n in sorted(extra) if f"| {n} |" in a.text or f'"{n}"' in a.full()]
    lab.add("card.exchange_plan.standard", "В карточке плана обмена только его стандартные реквизиты", "| ЭтотУзел |" in a.text and not shown, call=a, expected="предопределённых данных у планов обмена нет, реквизитов " + ", ".join(sorted(extra)) + " тоже",
            actual="лишние: " + ", ".join(shown) + "\n\n" + a.short() if shown else "", **kw)
    a = lab.call("dump", "symbol_info", {"symbol": "ПланОбмена.Филиалы"})
    names = [x.get("name") for x in a.data.get("members") or []]
    lab.add("symbol.exchange_plan.standard", "symbol_info: у плана обмена только его стандартные реквизиты", "ЭтотУзел" in names and not extra & set(names), tool="symbol_info", table=X, cause="card-content", call=a, expected="без реквизитов " + ", ".join(sorted(extra)))
    a = card("ChartOfAccounts", "Хозрасчетный")
    lab.add("card.accounts", "Предопределённые счета", all(w in a.full() for w in ("Товары", "Касса", "Active")), call=a, expected="счета 41 и 50 с видом", **{**kw, "table": F})
    a = card("ScheduledJob", "ЗагрузкаКурсов")
    lab.add("card.job", "Обработчик регламентного задания", "ОбщегоНазначения.ОкруглитьСумму" in a.text, call=a, expected="CommonModule.ОбщегоНазначения.ОкруглитьСумму", **kw)
    a = card("Subsystem", "Продажи")
    lab.add("card.subsystem", "Состав подсистемы", all(w in a.full() for w in ("ЗаказПокупателя", "Розница")), call=a, expected="состав и вложенные подсистемы", **kw)
    a = card("EventSubscription", "ПриЗаписиВладельца")
    lab.add("card.subscription", "Подписка: источник, событие, обработчик", all(w in a.text for w in ("Владелец", "BeforeDelete", "ПриЗаписиСправочника")), call=a, expected="источник, событие, обработчик", **kw)
    a = card("HTTPService", "Обмен")
    lab.add("card.http", "HTTP-сервис: шаблоны и методы", all(w in a.text for w in ("/orders/{id}", "ЗаказыПолучить", "POST")), call=a, expected="шаблон адреса и методы", **kw)
    a = card("CommonModule", "Цены")
    lab.add("card.common_module", "Общий модуль: флаги", a.ok and "server" in a.full().lower(), call=a, expected="флаги модуля", **{**kw, "cause": "card-kinds"})
    info = lab.call("dump", "metadata info", {})
    lab.add("info.modes", "Режимы совместимости и модальности", "Version8_3_21" in info.text and "DontUse" in info.text, tool="metadata info", table=X, cause="card-content", call=info, expected="Version8_3_21 и DontUse")
    lab.add("info.version", "Версия и поставщик конфигурации", m.CONFIG["version"] in info.full(), tool="metadata info", table=X, sev="minor", cause="card-property", call=info, expected=m.CONFIG["version"])
    for form, kind, ok_kind in (("английское", "Document", True), ("множественное", "Документы", False), ("регистр", "документ", True)):
        a = lab.call("dump", "metadata object", {"object_type": kind, "object_name": "Оплата"})
        lab.add(f"spelling.{form}", f"Вид {kind}: карточка или подсказка", "Документ.Оплата" in a.text or (not a.ok and "Документ" in a.text.replace(kind, "")), tool="metadata object", param="object_type", sev="major" if ok_kind else "minor", cause="kind-spelling", call=a, expected="карточка или отказ с верным написанием «Документ»")
    a = lab.call("dump", "metadata object", {"object_type": "Справочник", "object_name": "склады"})
    lab.add("spelling.name_case", "Регистр имени объекта не важен", "Справочник.Склады" in a.text, tool="metadata object", param="object_name", sev="minor", cause="kind-spelling", call=a, expected="карточка справочника Склады")
    sub = lab.call("dump", "metadata tree", {"filter": "Догов"})
    desc = lab.params("metadata tree").get("filter", {}).get("description") or ""
    lab.add("metadata tree.filter.substring", "filter действует, как описано", "Договоры" in sub.text or "substring" not in desc, tool="metadata tree", param="filter", area="param", cause="filter-doc", call=sub, expected=f"описание обещает: «{desc}»")
    lab.add("metadata tree.structured", "Дерево есть в structuredContent", isinstance(lab.call("dump", "metadata tree", {}).sc, dict), tool="metadata tree", sev="minor", cause="no-structure", call=lab.call("dump", "metadata tree", {}), expected="объекты в structuredContent, как у live-дерева и карточки")


def forms(lab: Lab) -> None:
    kw: dict[str, Any] = {"tool": "metadata form", "table": F, "cause": "form-content"}
    a = lab.call("dump", "metadata form", {**ORDER, "form_name": "ФормаДокумента", "max_output_tokens": 50000}, keep=True)
    o = a.data.get("object", {}).get("form") or a.data.get("object") or {}
    els = {e["name"]: e for e in o.get("elements") or []}
    lab.add("form.elements", "Элементы формы и вложенность", {"ГруппаШапка", "Контрагент", "Срочный", "Страницы", "СтраницаТовары", "Товары", "ТоварыНоменклатура", "Заполнить", "Надпись"} <= set(els) and els["Контрагент"]["parent_id"] == els["ГруппаШапка"]["id"], call=a, expected="все элементы, у Контрагент родитель ГруппаШапка", **kw)
    lab.add("form.data_path", "Путь к данным элемента", bool(els) and "Контрагент" in json.dumps(els.get("Контрагент", {}).get("data_path"), ensure_ascii=False), call=a, expected="Объект.Контрагент", **kw)
    b = {(x["owner"], x["event"], x["procedure"]) for x in o.get("bindings") or []}
    want = {("Контрагент", "OnChange", "КонтрагентПриИзменении"), ("Товары", "OnEditEnd", "ТоварыПриОкончанииРедактирования"), ("Заполнить", "Action", "ЗаполнитьТовары")}
    lab.add("form.bindings", "Обработчики событий и команд", want <= b and any(e == "OnOpen" and p == "ПриОткрытии" for _, e, p in b), call=a, expected="события элементов, формы и команда", actual="", **kw)
    at = [tuple(x["path"]) for x in o.get("attributes") or []]
    lab.add("form.attributes", "Реквизиты формы с колонками", ("Объект",) in at and ("Подбор",) in at and any("Остаток" in p for p in at), call=a, expected="Объект, Подбор и колонка Остаток", **kw)
    big = lab.call("dump", "metadata form", {**ORDER, "form_name": "ФормаДокумента", "max_output_tokens": 1500})
    lab.add("form.budget", "Форма больше бюджета показана частично", big.data.get("object") is not None and "Контрагент" in big.full(), tool="metadata form", param="max_output_tokens", table=F, cause="card-all-or-nothing", call=big, expected="поместившаяся часть и сколько осталось")
    big = lab.call("dump", "metadata object", {**ORDER, "max_output_tokens": 700})
    lab.add("card.budget", "Карточка больше бюджета показана частично", big.data.get("object") is not None and "ЗаказПокупателя" in big.full(), tool="metadata object", param="max_output_tokens", table=X, cause="card-all-or-nothing", call=big, expected="поместившаяся часть и сколько осталось")
    a = lab.call("dump", "metadata form", {"object_type": "ОбщаяФорма", "form_name": "ФормаВопроса"})
    lab.add("form.common", "Общая форма открывается без владельца", "ПолеВопроса" in a.full(), call=a, expected="элемент ПолеВопроса", **kw)
    a = lab.call("dump", "metadata template", {"object_type": "Отчет", "object_name": "АнализПродаж", "template_name": "ОсновнаяСхема"}, keep=True)
    lab.add("template.schema", "Схема компоновки: запрос, поле, параметр", all(w in a.full() for w in ("ВЫБРАТЬ Т.Ссылка", "Номенклатура", "Период")), tool="metadata template", table=F, cause="form-content", call=a, expected="запрос, поле и параметр")


# ─────────────────────────── вызовы ──────────────────────────────────────────

CALLERS = {"Прямо": (1, True), "ДваРаза": (2, True), "ЧерезПеременную": (1, True), "ДругимРегистром": (1, True), "ВСтрокеИКомментарии": (0, True), "ОдноимённыйПараметр": (0, False)}
HOW = {"Прямо": "прямой вызов", "ДваРаза": "два вызова в одном методе", "ЧерезПеременную": "вызов через ОбщийМодуль(\"Цены\") в переменной", "ДругимРегистром": "вызов в другом регистре", "ВСтрокеИКомментарии": "текст в строке и комментарии не вызов", "ОдноимённыйПараметр": "параметр Цены — не общий модуль Цены"}


def calls(lab: Lab) -> None:
    g = lab.call("dump", "graph callers", {"id": PRICE, "call_sites": True, "max_nodes": 500}, keep=True)
    sites = {e["from"].rsplit("/", 1)[1]: e.get("call_sites_total", 0) for e in edges(g)}
    r = lab.call("dump", "references", {"symbol": "Цены.Пересчитать", "include_declaration": False, "limit": 500}, keep=True)
    text = m.M_CALLS
    spans = [(x["name"], x["line"]) for x in methods(text)]
    where = lambda line: [n for n, at in spans if at <= line][-1]  # noqa: E731
    found: dict[str, int] = {}
    for x in refs(r):
        if x["location"]["path"].startswith("CommonModules/Запуск/"):
            n = where(x["location"]["range"]["start_line"])
            found[n] = found.get(n, 0) + 1
    for name, (n, strict) in CALLERS.items():
        kw = {"lang": HOW[name], "sev": "major" if strict else "minor"}
        lab.add(f"calls.{name}.граф", f"Граф: {HOW[name]}", g.ok and sites.get(name, 0) == n, tool="graph callers", table=G, cause="shadowed-name" if name.startswith("Одно") else "calls-graph", call=g, expected=f"мест вызова: {n}", actual=f"мест вызова: {sites.get(name, 0)}\n\n{g.short(700)}", **kw)
        lab.add(f"calls.{name}.ссылки", f"references: {HOW[name]}", r.ok and found.get(name, 0) == n, tool="references", table="Модули BSL", cause="shadowed-name" if name.startswith("Одно") else "calls-references", call=r, expected=f"вхождений: {n}", actual=f"вхождений: {found.get(name, 0)}, total {r.data.get('total')}, полнота {r.data.get('freshness', {}).get('completeness', {}).get('status')}\n\n{r.short(600)}", **kw)
    u = lab.call("dump", "symbol_info", {"symbol": "Цены.Пересчитать"})
    count = sum(n for n, _ in CALLERS.values()) + sites.get("ОдноимённыйПараметр", 0)  # про лишний вызов говорит calls.ОдноимённыйПараметр
    lab.add("usages.count", "usages.count равен числу вызовов", (u.data.get("usages") or {}).get("count") == count, tool="symbol_info", table=G, cause="calls-graph", call=u, expected=f"count {count}")
    a = lab.call("dump", "graph callers", {"id": "method/common/Цены/НикемНеВызывается"})
    lab.add("calls.none", "У невызываемого метода вызывающих нет", a.ok and not a.soft and "НикемНеВызывается" in a.text and not edges(a), tool="graph callers", table=G, cause="calls-graph", call=a, expected="пустой список")
    for cid, title, target, src, cause in (
        ("calls.subscription", "Подписка на событие связана с обработчиком", "method/common/РаботаСЗаказами/ПередЗаписьюЗаказа", "ПередЗаписьюЗаказа", "calls-metadata"), ("calls.object_module", "Вызов из модуля объекта", "method/common/РаботаСЗаказами/ОбработатьЗаказ", "Document/ЗаказПокупателя", "calls-graph"),
        ("calls.job", "Регламентное задание связано с обработчиком", "method/common/ОбщегоНазначения/ОкруглитьСумму", "ScheduledJob", "calls-metadata")):
        a = lab.call("dump", "graph callers", {"id": target})
        lab.add(cid, title, src in json.dumps(edges(a), ensure_ascii=False), tool="graph callers", table=G, cause=cause, call=a, expected=f"среди вызывающих {src}")
    a = lab.call("dump", "graph neighbors", {"id": "mdo/Catalog/Номенклатура", "edge_kinds": ["query_ref"]})
    lab.add("calls.query", "Таблица из запроса связана с методом", "method/common/РаботаСЗаказами/ОбработатьЗаказ" in json.dumps(edges(a), ensure_ascii=False), tool="graph neighbors", table=G, cause="calls-metadata", call=a, expected="ОбработатьЗаказ читает справочник Номенклатура")
    a = lab.call("dump", "graph callees", {"id": "method/object/Document/ЗаказПокупателя/ОбработкаПроведения"})
    lab.add("calls.movement", "Движения документа связаны с регистром", "ТоварыНаСкладах" in json.dumps(edges(a), ensure_ascii=False), tool="graph callees", table=G, cause="calls-metadata", call=a, expected="регистр ТоварыНаСкладах")
    a = lab.call("dump", "references", {"symbol": "Справочник.Номенклатура", "limit": 500})
    paths = {x["location"]["path"] for x in refs(a)}
    lab.add("references.metadata", "Ссылки на справочник: запрос и XML", any("РаботаСЗаказами" in p for p in paths) and any(p.endswith(".xml") for p in paths), tool="references", table=X, cause="calls-references", call=a, expected="запрос в модуле и типы реквизитов в XML")


def maps(lab: Lab) -> None:
    """Карта файла, поиск и диагностика по каждому модулю эталона."""
    for path, text in sorted(m.dump_files().items()):
        if not path.endswith(".bsl"):
            continue
        want = sorted((x["name"], x["kind"], x["line"], x["export"], tuple(x["params"])) for x in methods(text))
        a = lab.call("dump", "outline", {"path": path, "root_id": "", "max_output_tokens": 50000})
        got = sorted((x["name"], x["kind"], x["range"]["start_line"], x["export"], tuple(p["name"] for p in x["params"])) for x in flat(a) if x["kind"] in ("function", "procedure"))
        lab.add(f"module.{path}.карта", f"outline: {path}", got == want, tool="outline", table="Модули BSL", cause="outline-wrong", call=a, expected=str(want)[:600], actual=str([x for x in got if x not in want] or got)[:600])
        word = m.marker(path) if m.marker(path) in text else methods(text)[0]["name"]
        a = lab.call("dump", "search search_code", {"query": word})
        lab.add(f"module.{path}.поиск", f"search_code: {path}", any(h["path"] == path for h in hits(a)), tool="search search_code", table=S, cause="search-miss", call=a, expected=f"находка в {path}")
        a = lab.call("dump", "graph resolve", {"query": word})
        lab.add(f"module.{path}.словарь", f"graph resolve: {path}", any(path in json.dumps(c, ensure_ascii=False) or c.get("id") for c in cands(a) if c.get("display") == word), tool="graph resolve", table=G, cause="search-miss", call=a, expected=f"метод {word}")
        a = lab.call("dump", "diagnostics file", {"path": path, "root_id": "", "min_severity": "hint"})
        lab.add(f"module.{path}.диагностика", f"diagnostics: {path}", a.ok and not a.soft and all(f["location"]["path"] == path for f in a.result["findings"]), tool="diagnostics file", table="Правила диагностики", cause="answer-error", call=a, expected="ответ без ошибки, все находки из этого модуля")
    a = lab.call("dump", "outline", {"path": "CommonModules/Цены/Ext/Module.bsl", "root_id": "", "mode": "regions"})
    lab.add("outline.regions", "Области модуля", [r["name"] for r in a.data.get("regions", [])] == [r[0] for r in regions(m.M_PRICES)], tool="outline", param="mode", table="Модули BSL", cause="outline-wrong", call=a, expected="ПрограммныйИнтерфейс")
    a = lab.call("dump", "outline", {"path": "CommonModules/Сложный/Ext/Module.bsl", "root_id": ""})
    f = next((x for x in flat(a) if x["name"] == "ВыбратьПоУмолчанию"), {})
    lab.add("outline.signature", "Директивы, Знач и умолчания", "at_server" in f.get("directives", []) and [p["by_value"] for p in f.get("params", [])] == [True, False] and f["params"][0]["default"].get("text") == '"Процедура"', tool="outline", table="Модули BSL", cause="outline-wrong", call=a, expected="at_server, Знач Параметр = \"Процедура\", Имя = Неопределено")
    a = lab.call("dump", "outline", {"path": "CommonModules/Длинный/Ext/Module.bsl", "root_id": "", "mode": "regions"})
    partial = a.data.get("freshness", {}).get("completeness", {}).get("status") == "partial"
    lab.add("outline.inner_region", "Область внутри метода показана или о ней сказано", "Колонки" in a.text or partial, tool="outline", param="mode", table="Модули BSL", sev="minor", cause="inner-region", call=a, expected="область Колонки либо completeness partial")


def search(lab: Lab) -> None:
    kw: dict[str, Any] = {"tool": "search search_code", "param": "query", "table": S}
    one = lab.call("dump", "search search_code", {"query": "ОкруглитьСумму"})
    low = lab.call("dump", "search search_code", {"query": "округлитьсумму"})
    lab.add("search.case", "Регистр запроса не важен", [h["path"] for h in hits(one)] == [h["path"] for h in hits(low)] and hits(one), cause="search-miss", call=low, expected="те же находки", **kw)
    a = lab.call("dump", "search search_code", {"query": "Цены.Пересчитать", "limit": 20})
    lab.add("search.qualified", "По «Модуль.Метод» есть определение", any(h.get("symbol") == "Пересчитать" for h in hits(a)), cause="search-qualified", call=a, expected="среди находок объявление Цены.Пересчитать", **kw)
    a = lab.call("dump", "search search_code", {"query": "ЗаполнитьТаблицу", "limit": 20})
    bad = [h.get("symbol") for h in hits(a) if "часть" in str(h.get("symbol")) or "часть" in str(h.get("graph_id"))]
    lab.add("search.long_method", "Длинный метод назван своим именем", hits(a) and not bad, cause="search-parts", call=a, expected="symbol ЗаполнитьТаблицу и рабочий graph_id", **kw)
    a = lab.call("dump", "search search_code", {"query": "НетТакогоСловаНигде"})
    lab.add("search.nothing", "Ничего не найдено — так и сказано", a.ok and not hits(a) and a.data.get("total") == 0, cause="search-miss", call=a, expected="0 находок", **kw)
    a = lab.call("dump", "search search_code", {"query": "ложнаявкомментарии"})
    lab.add("search.comments", "Слово из комментария находится", any("/Сложный/" in h["path"] for h in hits(a)), sev="minor", cause="search-miss", call=a, expected="модуль Сложный", **kw)
    files, wrong = m.dump_files(), []
    for h in hits(one):
        line = files[h["path"]].split("\n")[h["line_start"] - 1]
        if h["symbol"] not in line or h["location"]["enclosing_range"]["start_line"] != h["line_start"] - 1:
            wrong.append(f"{h['symbol']}, строка {h['line_start']}: {line}")
    lab.add("search.lines", "Номера строк указывают на объявление", bool(hits(one)) and not wrong, cause="position-wrong", call=one, expected="line_start указывает на объявление", actual="\n".join(wrong), **kw)


def addresses(lab: Lab) -> None:
    """Каждый адрес из ответа обязан принимать тот инструмент, который он называет."""
    bad: dict[str, list[str]] = {k: [] for k in ("symbol", "graph_id", "location", "syntax_help")}
    tried = dict.fromkeys(bad, 0)
    for q in ("Пересчитать", "Номенклатура", "Хозрасчетный", "ФормаДокумента", "СтрНайти", "Контрагент", "Менеджер", "Розница", "ПоказатьОстатки", "Обмен"):
        for c in cands(lab.call("dump", "graph resolve", {"query": q, "top": 12})):
            ad = c.get("address", {})
            for key in ad:
                if key not in bad or tried[key] > 40:
                    continue
                tried[key] += 1
                if key == "symbol":
                    a = lab.call("dump", "symbol_info", {"symbol": ad[key]})
                    ok = (a.data.get("status") == "ok" or a.data.get("total", 0) > 1) and ad[key].split(".")[-1] in a.text
                elif key == "graph_id":
                    a = lab.call("dump", "graph node", {"id": ad[key]})
                    ok = a.ok and (a.result.get("node") or {}).get("id") == ad[key]
                elif key == "syntax_help":
                    a = lab.call("dump", "syntax_help", ad[key])
                    ok = a.ok and "не найдена" not in a.text and ad[key]["name"] in a.text
                else:
                    if not ad[key]["path"].endswith(".bsl"):
                        continue
                    a = lab.call("dump", "outline", {"path": ad[key]["path"], "root_id": ad[key]["root_id"]})
                    ok = a.ok and (a.data.get("location") or {}).get("path") == ad[key]["path"]
                if not ok:
                    bad[key].append(f"{json.dumps(ad[key], ensure_ascii=False)[:160]} → {a.tool}: {a.short(160)}")
    who = {"symbol": "symbol_info", "graph_id": "graph node", "location": "outline", "syntax_help": "syntax_help"}
    for key, rows in bad.items():
        lab.add(f"address.{key}", f"Адрес {key} принимает {who[key]}", not rows, tool="graph resolve", table=G, cause="address-dead", expected=f"все {tried[key]} адресов рабочие", actual="\n".join(rows[:6]))
    a = lab.call("dump", "diagnostics file", fx.MOD)
    gids = {f["graph_id"] for f in a.result.get("findings", []) if f.get("graph_id")}
    dead = [g for g in gids if (lab.call("dump", "graph node", {"id": g}).result.get("node") or {}).get("id") != g]
    lab.add("address.finding", "graph_id находки открывается в graph", bool(gids) and not dead, tool="diagnostics file", table=G, cause="address-dead", call=a, expected="узел найден", actual=", ".join(dead))


def platform(lab: Lab) -> None:
    kw: dict[str, Any] = {"tool": "syntax_help", "param": "name", "table": D}
    for cid, name, want, title in (("en", "BeginTransaction", "НачатьТранзакцию", "английское имя функции"), ("type", "Array", "Массив", "английское имя типа"), ("case", "начатьтранзакцию", "НачатьТранзакцию", "другой регистр"),
                                   ("keyword", "Если", "Тогда", "ключевое слово"), ("property", "Справочники", "СправочникиМенеджер", "свойство глобального контекста")):
        a = lab.call("dump", "syntax_help", {"name": name}, keep=True)
        lab.add(f"syntax_help.{cid}", f"syntax_help: {title}", want in a.text, cause="help-miss", call=a, expected=want, **kw)
    a = lab.call("dump", "syntax_help", {"name": "Добавить"})
    lab.add("syntax_help.many", "Метод многих типов: назван хотя бы список типов", "Добавить" in a.text, cause="help-empty", call=a, expected="перечень типов с этим методом", **kw)
    a = lab.call("dump", "syntax_help", {"name": "FindByCode"})
    lab.add("syntax_help.en_member", "Английское имя метода без типа", "НайтиПоКоду" in a.text or "FindByCode" in a.text.replace("не найдена: FindByCode", ""), sev="minor", cause="help-miss", call=a, expected="карточка НайтиПоКоду", **kw)
    a = lab.call("dump", "syntax_help", {"name": "Массив.Добавить"})
    lab.add("syntax_help.dotted", "Имя с точкой: Массив.Добавить", "Array.Add" in a.text or "type_name" in a.text, sev="minor", cause="help-dotted", call=a, expected="карточка метода или подсказка про type_name", **kw)
    a = lab.call("dump", "syntax_help", {"name": "НайтиПоКоду"})
    lab.add("syntax_help.entities", "В тексте нет HTML-подстановок", "НайтиПоКоду" in a.text and "&lt;" not in a.text, sev="minor", cause="html-entities", call=a, expected="<Имя справочника>, а не &lt;Имя справочника&gt;", **kw)


def snippets(lab: Lab) -> None:
    kw: dict[str, Any] = {"tool": "diagnostics snippet", "param": "code", "table": "Правила диагностики"}
    a = lab.call("dump", "diagnostics snippet", {"code": "Процедура Выполнить1()\n\n\tА = 1;\nКонецПроцедуры\n", "codes": ["ConsecutiveEmptyLines"], "min_severity": "hint"})
    lab.add("snippet.empty_lines", "Перевод строки в конце кода не даёт находку", a.ok and not codes(a), cause="snippet-wrapper", sev="minor", call=a, expected="находок нет: лишних пустых строк в коде нет", **kw)
    a = lab.call("dump", "diagnostics snippet", {"code": "Б = 1;\nА = А;"})
    f = [x for x in a.result.get("findings", []) if x["code"] == "SelfAssign"]
    lab.add("snippet.range", "Строки считаются от начала кода", bool(f) and f[0]["range"]["start_line"] == 1, cause="position-wrong", call=a, expected="находка во второй строке (1 от нуля)", **kw)
    a = lab.call("dump", "diagnostics snippet", {"code": "Если А Тогда"})
    lab.add("snippet.parse", "Незакрытое условие — ParseError", "ParseError" in codes(a), cause="rule-lost", call=a, expected="ParseError", **kw)
    file = lambda: lab.call("dump", "diagnostics file", {"path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl", "root_id": ""}, again=True).result  # noqa: E731
    before = file()
    lab.call("dump", "diagnostics snippet", {"code": "Процедура Временная() Экспорт\nКонецПроцедуры", "path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl", "root_id": ""}, again=True)
    after = file()
    same = all(before.get(k) == after.get(k) for k in ("error", "counts", "findings"))  # прочее - о самом ответе: у нового поля вроде времени работы значения будут разными
    lab.add("snippet.isolated", "snippet не меняет ответы о файле", same, cause="snippet-wrapper", expected="ответ file прежний", actual=json.dumps(after, ensure_ascii=False)[:600], **kw)


def told_line(text: str) -> int | None:
    """Номер строки у первого замечания: «строка 2, позиция 3» или «2:3»."""
    at = re.search(r"(?m)^  \[\w+\] (?:строка )?(\d+)(?:, позиция |:)\d+", text)
    return int(at[1]) if at else None


def queries(lab: Lab) -> None:
    kw: dict[str, Any] = {"tool": "query validate", "param": "query", "table": X}
    a = lab.call("dump", "query validate", {"query": "ВЫБРАТЬ Т.НетТакогоПоля КАК П ИЗ Справочник.Номенклатура КАК Т"})
    lab.add("query.unknown_field", "Несуществующее поле замечено", "UnknownFieldInQuery" in a.full(), cause="query-check", call=a, expected="UnknownFieldInQuery", **kw)
    a = lab.call("dump", "query validate", {"query": "ВЫБРАТЬ Т.Ссылка КАК П ИЗ Справочник.НетТакого КАК Т"})
    lab.add("query.unknown_table", "Несуществующая таблица замечена", "QueryToMissingMetadata" in a.full(), cause="query-check", call=a, expected="QueryToMissingMetadata", **kw)
    a = lab.call("dump", "query validate", {"query": "// остатки\n" + SELECT})
    lab.add("query.comment", "Комментарий в начале запроса допустим", "QueryParseError" not in a.full() and a.ok, cause="query-check", call=a, expected="замечаний разбора нет", **kw)
    a = lab.call("dump", "query validate", {"query": "ВЫБРАТЬ 1 КАК А\nИЗ"})
    d = [x for r in a.data.get("results", []) for x in r.get("diagnostics", [])]
    line = d[0]["start_line"] if d else None
    lab.add("query.position_text", "Номера строк в тексте считаются от единицы", line is not None and told_line(a.text) == line + 1, sev="minor", cause="position-text", call=a, expected="строка 2: в тексте для людей счёт от единицы, как в Конфигураторе", **kw)


# ─────────────────────────── живая база ──────────────────────────────────────

def live(lab: Lab) -> None:
    ok = {"connection": "ok"}
    a = lab.call("live", "query execute", {"query": SELECT, **ok}, keep=True)
    widths = {len(re.findall(r"(?<!\\)\|", row)) for row in a.text.split("\n") if row.startswith("|")}
    lab.add("live.table", "Знак | в значении не ломает таблицу", len(widths) == 1, tool="query execute", table="1С: query", cause="table-pipe", call=a, expected="во всех строках таблицы поровну столбцов")
    lab.add("live.newline", "Перевод строки в значении не рвёт строку таблицы", "Стол письменный" in a.text, tool="query execute", table="1С: query", cause="table-pipe", call=a, expected="«Стол письменный» в одной строке")
    lab.add("live.auth", "Имя и пароль уходят из переменных окружения", a.ok and bool(a.seen) and a.seen[-1]["auth"] == f"Администратор:{PASSWORD}", tool="query execute", table="1С: query", area="contract", cause="live-contract", call=a, expected=f"Basic Администратор:{PASSWORD}", actual="не то имя или пароль")
    a = lab.call("live", "query execute", {"query": "УНИЧТОЖИТЬ ВТ", **ok})
    lab.add("live.only_select", "Запрос не на чтение отклонён до обращения к базе", a.refuses() and not a.seen, tool="query execute", param="query", area="contract", sev="crit", cause="live-contract", call=a, expected="отказ, в базу ничего не ушло")
    a = lab.call("live", "query execute", {"query": "// остатки\n" + SELECT, **ok})
    gate = lab.facts.get("ext.query_gate")
    lab.add("live.query_comment", "Запрос с комментарием в начале доходит и исполняется", None if gate is None else a.ok and not gate, tool="query execute", param="query", area="source", table="1С: query", cause="gate-mismatch", call=a, expected="сервер и расширение одинаково понимают, что это ВЫБРАТЬ", note="" if gate is not None else "нужны исходники",
            actual="Сервер пропускает запрос, а расширение смотрит только на первые 10 знаков и отвечает «Only SELECT queries allowed»." if gate else "")
    a = lab.call("live", "query execute", {"query": SELECT + " ГДЕ Т.Дата = &Дата", "parameters": {"Дата": "2026-07-05"}, **ok})
    raw = (a.body or {}).get("parameters", {}).get("Дата") == "2026-07-05"
    dates = lab.facts.get("ext.query_dates")
    lab.add("live.query_date", "Дата в параметрах становится датой", None if dates is None else not raw or dates, tool="query execute", param="parameters", area="source", table="1С: query", cause="query-date", call=a, expected="сервер или расширение превращает ISO-дату в тип Дата", note="" if dates is not None else "нужны исходники",
            actual="В базу уходит строка, а расширение передаёт её в УстановитьПараметр без преобразования.")
    a = lab.call("live", "query execute", {"query": SELECT, "parameters": {"&Склад": 1}, **ok})
    lab.add("live.query_amp", "Имя параметра с & исправлено или отклонено", a.refuses("&") or "&Склад" not in str((a.body or {}).get("parameters")), tool="query execute", param="parameters", area="contract", table="1С: query", cause="query-amp", call=a, expected="ушло имя «Склад» или отказ до обращения к базе")
    a = lab.call("live", "execute run", {"code": "Сообщить(1);", **ok}, keep=True)
    lab.add("live.messages", "Сообщения идут в порядке вывода", "Первое" in a.text and a.text.index("Первое") < a.text.index("Второе"), tool="execute run", table="1С: execute", cause="live-contract", call=a, expected="Первое, затем Второе")
    a = lab.call("live", "execute eval", {"code": "Неопределено", **ok})
    lab.add("live.undefined", "Неопределено показано словом", "Результат: Неопределено" in a.text, tool="execute eval", table="1С: eval", sev="minor", cause="undefined-blank", call=a, expected="Результат: Неопределено")
    for cid, args, want, words in (("level", {"level": NO_LEVEL}, "отказ со списком уровней", ("level", "уров")), ("date", {"date_from": "вчера"}, "отказ: дата в формате ISO", ("date_from", "ISO", "дат"))):
        a = lab.call("live", "event_log", {**args, **ok})
        lab.add(f"live.log_{cid}", f"Непонятный отбор {next(iter(args))} отклонён", a.refuses(*words), tool="event_log", param=next(iter(args)), area="contract", table="1С: event-log", cause="log-filter", call=a, expected=want)
    a = lab.call("live", "event_log", {"date_to": "2026-07-05", **ok})
    eod = lab.facts.get("ext.log_end_of_day")
    lab.add("live.log_date_to", "date_to без времени включает весь день", None if eod is None else eod or str((a.body or {}).get("date_to")) != "2026-07-05", tool="event_log", param="date_to", area="source", table="1С: event-log", cause="log-date-to", call=a, expected="граница 2026-07-05 23:59:59: в описании она включительная", note="" if eod is not None else "нужны исходники")
    a = lab.call("live", "event_log", {"date_from": "2026-08-01", "date_to": "2026-07-01", **ok})
    lab.add("live.log_order", "Перепутанные границы периода замечены", a.refuses("date"), tool="event_log", param="date_to", area="contract", table="1С: event-log", sev="minor", cause="log-order", call=a, expected="отказ: date_from позже date_to")
    a = lab.call("live", "metadata tree", {"mode": "infobase", "meta_type": "Справочник", **ok})
    lab.add("live.meta_type", "Неверная коллекция: подсказано верное имя", a.refuses("Справочники"), tool="metadata tree", param="meta_type", area="contract", table="1С: metadata", sev="minor", cause="kind-spelling", call=a, expected="отказ, где названо «Справочники»")
    a = lab.call("live", "query execute", {"query": SELECT})
    lab.add("live.which_connection", "Без connection перечислены подключения", a.refuses("readonly"), tool="query execute", param="connection", cause="refusal-silent", call=a, expected="отказ со списком подключений")


FAULT_UNITS = {"query execute": {"query": SELECT}, "query validate": {"query": SELECT}, "execute check": {"code": "А = 1;"}, "execute run": {"code": "А = 1;"}, "execute eval": {"code": "1"}, "event_log": {},
               "metadata tree": {"mode": "infobase", "meta_type": "Справочники"}, "metadata object": {"mode": "infobase", "object_type": "Справочники", "object_name": "Склады"}}


def faults(lab: Lab) -> None:
    leaks = []
    for mode, title in FAULTS.items():
        for unit, args in FAULT_UNITS.items():
            if mode == "slow" and unit != "execute run":
                continue
            a = lab.call("faults", unit, {**args, "connection": mode})
            results = a.data.get("results")
            if isinstance(results, list):
                plat = next((r for r in results if isinstance(r, dict) and r.get("backend") == "platform"), None)
                plat_err = bool(plat and plat.get("error") and plat.get("valid") is not True)
            else:
                part = re.split(r"\r?\n[ \t]*\r?\n", a.text.split("Проверка платформой 1С", 1)[1], maxsplit=1)[0] if "Проверка платформой 1С" in a.text else ""
                plat_err = bool(part) and ("проверка не выполнена" in part or "✗" in part) and "принят платформой" not in part
            refused = a.kind in ("refusal", "protocol") or (unit == "query validate" and a.ok and plat_err)
            t = a.full()
            clear = {"e401": "401" in t, "e403": "403" in t, "e404": "404" in t, "e500": "500" in t, "slow": "timeout" in t or "unknown_execution_state" in t}.get(mode, "JSON" in t or "HTML" in t)
            advice = {"e401": ("парол", "password", "учётн", "учетн", "user_env"), "e403": ("прав", "роль", "role", "permission"), "e404": ("публик", "publish", "service"), "html": ("HTML", "адрес", "hs/")}.get(mode, ("",))
            lab.add(f"fault.{mode}.{unit}", f"{unit}: {title}", refused and clear, tool=unit, area="contract", cause="fault-silent", call=a, expected="отказ, где названа причина")
            if mode in ("e401", "e403", "html") and refused:
                lab.add(f"fault_advice.{mode}.{unit}", f"{unit}: совет при сбое «{title}»", any(w.lower() in t.replace(HTML_NAME, "").lower() for w in advice), tool=unit, area="contract", sev="minor", cause="fault-advice", call=a, expected="что проверить: " + {"e401": "имя и пароль", "e403": "роль пользователя", "html": "адрес HTTP-сервиса"}[mode])
            if PASSWORD in t:
                leaks.append(f"{unit}, {title}")
        lab.add(f"fault.{mode}.alive", f"Сервер жив: {title}", lab.stands["faults"].alive, area="contract", sev="crit", cause="server-down", expected="процесс работает")
    lab.add("live.password", "Пароль не попадает в ответ", not leaks, area="contract", sev="crit", cause="secret-leak", expected="пароля в ответе нет", actual="; ".join(leaks))


HTML_NAME = "html"


# ─────────────────────────── расширение и необычные файлы ─────────────────────

def extension(lab: Lab) -> None:
    s, own = "ext", "др_Цены"
    a = lab.call(s, "search search_code", {"query": "МаркерСвоегоМодуля"})
    lab.add("ext.search", "Модуль расширения находится поиском", any(h["root_id"] == fx.ROOT for h in hits(a)), tool="search search_code", table="Расширения", cause="ext-miss", call=a, expected=f"находка с root_id {fx.ROOT}")
    a = lab.call(s, "graph callers", {"id": "method/common/Цены/Курс"})
    lab.add("ext.graph", "Вызов из расширения виден в графе", any("др_Скидка" in i for i in ids(a)), tool="graph callers", table="Расширения", cause="ext-miss", call=a, expected="др_Скидка среди вызывающих")
    a = lab.call(s, "references", {"symbol": "Цены.Курс"})
    lab.add("ext.references", "Вызов из расширения виден в references", any(r["location"]["root_id"] == fx.ROOT for r in refs(a)), tool="references", table="Расширения", cause="ext-miss", call=a, expected="вхождение из расширения")
    a = lab.call(s, "metadata tree", {"filter": "ОбщийМодуль"})
    lab.add("ext.tree", "Объекты расширения есть в дереве", own in a.text, tool="metadata tree", table="Расширения", cause="ext-tree", call=a, expected=own)
    a = lab.call(s, "metadata object", {**ORDER, "max_output_tokens": 50000})
    lab.add("ext.card", "Реквизит расширения есть в карточке", "др_Поле" in a.text, tool="metadata object", table="Расширения", cause="ext-miss", call=a, expected="др_Поле")
    a = lab.call(s, "metadata form", ORDER)
    lab.add("ext.forms", "Форма расширения есть в списке", "др_Форма" in a.text, tool="metadata form", table="Расширения", sev="minor", cause="ext-tree", call=a, expected="др_Форма или пометка, что формы расширений не показаны")
    a = lab.call(s, "metadata form", {**ORDER, "form_name": "др_Форма", "root_id": "Доработки", "max_output_tokens": 50000})
    binds = (a.data.get("object", {}).get("form") or a.data.get("object") or {}).get("bindings", [])
    kinds_ = [b.get("call_type") for b in binds if b["event"] == "OnOpen"]
    lab.add("ext.form_handlers", "Обработчики «до» и «после» показаны оба", sorted(map(str, kinds_)) == ["After", "Before"], tool="metadata form", table="Расширения", cause="form-content", call=a, expected="Before и After")
    print_ = {b.get("call_type"): b.get("procedure") for b in binds if b.get("owner") == "др_Печать"}
    lab.add("ext.form_command", "Обработчики команды «до» и «после» показаны оба", print_ == {"Before": "др_ПечатьПеред", "After": "др_ПечатьПосле"}, tool="metadata form", table="Расширения", cause="form-content", call=a, expected="Before → др_ПечатьПеред и After → др_ПечатьПосле",
            actual=json.dumps(print_, ensure_ascii=False))
    a = lab.call(s, "symbol_info", {"symbol": "ОбщегоНазначения.ОкруглитьСумму"})
    lab.add("ext.weaving", "Перехватчик виден среди определений", {d["role"] for d in a.data.get("definitions", [])} == {"base", "instead"}, tool="symbol_info", table="Расширения", cause="ext-miss", call=a, expected="роли base и instead")
    a = lab.call(s, "graph callers", {"id": "method/common/ОбщегоНазначения/ОкруглитьСумму"})
    lab.add("ext.weaving_graph", "Перехватчик связан с методом в графе", any("др_ОкруглитьСумму" in i for i in ids(a)), tool="graph callers", table="Расширения", sev="minor", cause="ext-weaving", call=a, expected="др_ОкруглитьСумму среди вызывающих")
    root = next((h["root_id"] for h in hits(lab.call(s, "search search_code", {"query": "МаркерСвоегоМодуля"}))), "")
    for unit, args, word in (("outline", {"path": f"CommonModules/{own}/Ext/Module.bsl"}, "др_Скидка"), ("diagnostics file", {"path": f"CommonModules/{own}/Ext/Module.bsl"}, f"CommonModules/{own}/"), ("metadata form", {**ORDER, "form_name": "др_Форма"}, "др_Поле"),
                             ("query validate", {"query": SELECT}, f'"{root}"')):
        a = lab.call(s, unit, {**args, "root_id": root})
        lab.add(f"ext.root_id.{unit}", f"root_id из ответа search принимает {unit}", a.ok and a.soft == "" and word in a.full(), tool=unit, param="root_id", table="Расширения", cause="root-id", call=a, expected=f"ответ для корня {root}, в нём есть {word}")


def odd(lab: Lab) -> None:
    for name, method in (("СBOM", "МетодСBOM"), ("СCRLF", "МетодСCRLF"), ("БезПеревода", "МетодБезПеревода"), ("ДлиннаяСтрока", "МетодСДлиннойСтрокой")):
        a = lab.call("odd", "search search_code", {"query": method})
        lab.add(f"layout.{name}", f"Модуль {name}: метод найден", any(h.get("symbol") == method for h in hits(a)), tool="search search_code", table=S, sev="minor" if name == "ДлиннаяСтрока" else "major", cause="search-long-line" if name == "ДлиннаяСтрока" else "search-miss", call=a, expected=method)
        a = lab.call("odd", "symbol_info", {"symbol": f"{name}.{method}"})
        lab.add(f"layout.{name}.сигнатура", f"Модуль {name}: сигнатура без лишних знаков", str(a.data.get("signature", "")).startswith("Функция " + method), tool="symbol_info", table="Модули BSL", sev="minor", cause="bom-signature", call=a, expected=f"Функция {method}(…)")
        place = [(x.get("location") or {}).get("range") or {} for x in a.data.get("definitions") or []]
        lab.add(f"layout.{name}.столбцы", f"Модуль {name}: место метода указывает на его имя", [(p.get("start_character"), p.get("end_character")) for p in place] == [(8, 8 + len(method))], tool="symbol_info", table="Модули BSL", sev="minor", cause="bom-signature", call=a,
                expected=f"символы 8-{8 + len(method)} строки 0", actual=json.dumps(place, ensure_ascii=False))
    p = "CommonModules/Кодировка1251/Ext/Module.bsl"
    read = "МетодВ1251" in lab.call("odd", "outline", {"path": p, "root_id": ""}).text  # 0.4.10 читает только UTF-8
    for unit, args in (("outline", {"path": p, "root_id": ""}), ("diagnostics file", {"path": p, "root_id": ""}), ("symbol_info", {"symbol": "Кодировка1251.МетодВ1251"}), ("references", {"symbol": "Кодировка1251.МетодВ1251"}), ("graph callers", {"id": "method/common/Кодировка1251/МетодВ1251"}), ("search search_code", {"query": "МетодВ1251"})):
        a = lab.call("odd", unit, args)
        lab.add(f"layout.cp1251.{unit}", f"{unit}: сказано, что часть файлов не прочитана", "unreadable" in a.full() or read and a.ok and not a.soft and ("findings" in a.result or "МетодВ1251" in a.text), tool=unit, table="Модули BSL" if unit != "search search_code" else S, cause="unreadable-silent", call=a, expected="причина unreadable_files в completeness или ответ по самому модулю")
    if lab.has("source_pause"):  # последней: во время паузы ответы этого стенда ждут
        kw: dict[str, Any] = {"tool": "source_pause", "area": "param", "cause": "param-no-effect"}
        on, off = lab.call("odd", "source_pause", {"action": "pause", "seconds": 600}), lab.call("odd", "source_pause", {"action": "resume"})
        lab.add("source_pause.seconds.effect", "seconds действует", on.data.get("paused") is True and 540 < (on.data.get("remaining_seconds") or 0) <= 660, param="seconds", call=on, expected="пауза около 600 с, а не 120 по умолчанию", **kw)
        lab.add("source_pause.action.effect", "action действует", on.data.get("paused") is True and off.data.get("paused") is False, param="action", call=off, expected="pause ставит паузу, resume снимает", **kw)
