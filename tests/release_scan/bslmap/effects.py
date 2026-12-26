"""Действие каждого параметра: вызов с ним обязан дать заранее известный ответ.

Строка: P(единица, параметр, стенд, остальные аргументы, значение, проверка, «что ожидаем»).
Проверка получает ответ a и ответ без параметра b (для обязательных b = None).
Параметр, которого здесь нет, на карте помечен «нет проверки». Стенды описаны в stands.py.
"""

from __future__ import annotations

import json
import re
from typing import Any, Callable, NamedTuple

ORDER = {"object_type": "Документ", "object_name": "ЗаказПокупателя"}
PRICE, CALLS = "method/common/Цены/Пересчитать", "CommonModules/Запуск/Ext/Module.bsl"
MOD = {"path": "CommonModules/РаботаСЗаказами/Ext/Module.bsl", "root_id": ""}
PRICES = {"path": "CommonModules/Цены/Ext/Module.bsl", "root_id": ""}
ROOT = "src/cfe/Доработки"  # так корень расширения называют search, outline, graph и diagnostics
SELF = "А = А;"
SELECT = "ВЫБРАТЬ Т.Наименование КАК Наименование ИЗ Справочник.Номенклатура КАК Т"

# Опорный вызов: (стенд, аргументы, что обязано быть в ответе). Третье отличает ответ на вопрос от удачного ответа про другой объект.
BASE: dict[str, tuple[str, dict[str, Any], str]] = {
    "search search_code": ("dump", {"query": "Пересчитать"}, PRICE), "search status": ("dump", {}, "ready"), "search find_docs": ("ref", {"query": "СтрНайти"}, "StrFind"), "search list_platform": ("dump", {"name": "СтрНайти"}, "StrFind"),
    "syntax_help": ("dump", {"name": "СтрНайти"}, "StrFind"), "symbol_info": ("dump", {"symbol": "Цены.Пересчитать"}, "Функция Пересчитать("), "outline": ("dump", PRICES, PRICES["path"]), "references": ("dump", {"symbol": "Цены.Пересчитать"}, PRICE),
    "graph overview": ("dump", {}, "top_by_centrality"), "graph node": ("dump", {"id": PRICE}, PRICE), "graph source": ("dump", {"ids": [PRICE]}, "Функция Пересчитать("), "graph neighbors": ("dump", {"id": PRICE}, PRICE), "graph callers": ("dump", {"id": PRICE}, PRICE),
    "graph callees": ("dump", {"id": "method/common/Запуск/ДваРаза"}, "method/common/Запуск/ДваРаза"), "graph resolve": ("dump", {"query": "Пересчитать"}, PRICE), "graph schema": ("dump", {}, "callees"), "graph status": ("dump", {}, "ready"),
    "metadata info": ("dump", {}, "ПроверочнаяКонфигурация"), "metadata tree": ("dump", {}, "ПроверочнаяКонфигурация"), "metadata object": ("dump", ORDER, "Документ.ЗаказПокупателя"), "metadata form": ("dump", ORDER, "ФормаДокумента"),
    "metadata template": ("dump", {"object_type": "Отчет", "object_name": "АнализПродаж"}, "ОсновнаяСхема"), "metadata status": ("dump", {}, "ready"),
    "diagnostics file": ("dump", MOD, MOD["path"]), "diagnostics snippet": ("dump", {"code": SELF}, "SelfAssign"), "diagnostics workspace": ("dump", {}, "aggregates"), "diagnostics catalog": ("dump", {}, "SelfAssign"), "diagnostics schema": ("dump", {}, "snippet"), "diagnostics status": ("dump", {}, "ready"),
    "query validate": ("dump", {"query": SELECT}, "checked_against_metadata"), "query execute": ("live", {"query": SELECT, "connection": "ok"}, "Кресло"), "query schema": ("dump", {}, "validate"),
    "execute check": ("live", {"code": "А = 1;", "connection": "ok"}, "valid"), "execute run": ("live", {"code": "А = 1;", "connection": "ok"}, "Второе"), "execute eval": ("live", {"code": "6 * 7", "connection": "ok"}, "42"), "event_log": ("live", {"connection": "ok"}, "Кассир"),
}


class P(NamedTuple):
    tool: str
    param: str
    stand: str
    rest: dict[str, Any]
    value: Any
    test: Callable
    want: str
    sev: str = "major"
    allow_refusal: bool = False


def hits(a: Any) -> list[dict]:
    return a.data.get("hits") or []


def edges(a: Any) -> list[dict]:
    return a.result.get("edges") or []


def ids(a: Any) -> list[str]:
    return [n["id"] for n in a.result.get("nodes") or []]


def codes(a: Any) -> list[str]:
    return [f["code"] for f in a.result.get("findings") or []]


def first(a: Any) -> list[str]:
    """Находки в первой строке кода."""
    return sorted(f["code"] for f in a.result.get("findings") or [] if f["range"]["start_line"] == 0)


def cands(a: Any) -> list[dict]:
    return a.result.get("candidates") or []


def refs(a: Any) -> list[dict]:
    return a.data.get("references") or []


def size(a: Any) -> int:
    return len(a.text.encode()) + (len(json.dumps(a.sc, ensure_ascii=False).encode()) if a.sc is not None else 0)


def flat(a: Any) -> list[dict]:
    """Все методы и переменные карты файла."""
    out: list[dict] = []

    def walk(n: dict) -> None:
        out.extend(n.get("members") or [])
        for r in n.get("regions") or []:
            walk(r)
    walk(a.data)
    return out


def budget_refusal(a: Any) -> bool:
    return a.refuses("budget_too_small", "too small", "слишком мал")


def marked(a: Any, *, drop: tuple[str, ...] = ()) -> bool:
    """В ответе есть ненулевая пометка об усечении (без содержимого полей из drop)."""
    text = json.dumps({k: v for k, v in a.data.items() if k not in drop}, ensure_ascii=False) if drop and a.data else a.full()
    marks = re.sub(r'"\w+": ?(?:false|null|0|"")(?=[,}\s])|"\w+": ?\[\s*\]', "", text)  # "truncated": false - не пометка
    return bool(re.search(r"budget_exhausted|budget_hint|output_budget|omitted|truncated|усеч[её]н", marks))


def cut(a: Any, b: Any) -> bool:
    """Ответ с малым бюджетом короче полного, и об усечении сказано."""
    if b is a or not b:
        return False
    return budget_refusal(a) or (a.ok and not a.soft and size(a) < size(b) and marked(a))


T = {"id": PRICE}
LIVE = {"connection": "ok"}
EFFECTS: list[P] = [
    # поиск
    P("search search_code", "query", "dump", {}, "ОкруглитьСумму", lambda a, b: hits(a) and hits(a)[0]["symbol"] == "ОкруглитьСумму", "первой идёт функция ОкруглитьСумму"),
    P("search search_code", "limit", "dump", {"query": "Процедура"}, 2, lambda a, b: len(hits(a)) == 2 < len(hits(b)), "2 находки"),
    P("search search_code", "max_output_tokens", "dump", {"query": "Процедура", "limit": 50}, 900, cut, "меньше находок и пометка об усечении", allow_refusal=True),
    P("search find_docs", "query", "ref", {}, "ТаблицаЗначений", lambda a, b: "ТаблицаЗначений" in a.text, "статьи про ТаблицаЗначений"),
    P("search find_docs", "limit", "ref", {"query": "Найти"}, 2, lambda a, b: len(hits(a)) == 2 < len(hits(b)), "2 статьи"),
    P("search find_docs", "max_output_tokens", "ref", {"query": "Найти", "limit": 50}, 900, cut, "меньше статей и пометка об усечении", allow_refusal=True),
    P("search list_platform", "name", "dump", {}, "НачатьТранзакцию", lambda a, b: "НачатьТранзакцию" in a.text and "СтрНайти" not in a.text, "только НачатьТранзакцию"),
    P("search list_platform", "kind", "dump", {"name": "Массив"}, "type", lambda a, b: "type: Массив" in a.text and "method:" not in a.text and "method:" in b.text, "только типы"),
    P("search list_platform", "max_output_tokens", "dump", {"name": "Найти"}, 900, cut, "короче и с пометкой об усечении", allow_refusal=True),
    P("syntax_help", "name", "dump", {}, "НачатьТранзакцию", lambda a, b: "BeginTransaction" in a.text, "карточка НачатьТранзакцию / BeginTransaction"),
    P("syntax_help", "type_name", "dump", {"name": "Добавить"}, "Массив", lambda a, b: "Array.Add" in a.text and "Array.Add" not in b.text.split("\n")[0], "метод Добавить у типа Массив"),
    P("syntax_help", "max_output_tokens", "dump", {"name": "ТаблицаЗначений"}, 300, cut, "короче и с пометкой об усечении", allow_refusal=True),
    P("syntax_help", "reference_id", "dump", {}, "@СтрНайти", lambda a, b: "StrFind" in a.text, "карточка по идентификатору из list_platform"),
    # символы
    P("symbol_info", "symbol", "dump", {}, "Справочник.Договоры.Сумма", lambda a, b: a.data.get("return_type") == "Число(15, 2)", "реквизит с типом Число(15, 2)"),
    P("symbol_info", "include", "dump", {"symbol": "Цены.Пересчитать"}, ["type"], lambda a, b: "doc" in b.data and "doc" not in a.data and a.data.get("return_type"), "тип есть, комментария и места нет"),
    P("symbol_info", "locale", "dump", {"symbol": "Справочник.Договоры.Сумма"}, "en", lambda a, b: "Number" in str(a.data.get("return_type")), "тип Number(15, 2)"),
    P("symbol_info", "member_name", "dump", {"symbol": "Справочник.Контрагенты"}, "инн", lambda a, b: [x["name"] for x in a.data.get("members", [])] == ["ИНН"], "в составе только ИНН"),
    P("symbol_info", "member_kind", "dump", {"symbol": "Справочник.Контрагенты"}, "tabular_section", lambda a, b: [x["name"] for x in a.data.get("members", [])] == ["КонтактнаяИнформация"], "только табличная часть"),
    P("symbol_info", "path", "dump", {"line": 3, "column": 26, "root_id": ""}, MOD["path"], lambda a, b: "ОкруглитьСумму" in str(a.data.get("symbol")), "символ этой строки — ОкруглитьСумму"),
    P("symbol_info", "line", "dump", {**MOD, "column": 26}, 3, lambda a, b: "ОкруглитьСумму" in str(a.data.get("symbol")), "символ в четвёртой строке — ОкруглитьСумму"),
    P("symbol_info", "column", "dump", {**MOD, "line": 3}, 26, lambda a, b: "ОкруглитьСумму" in str(a.data.get("symbol")) and "ОкруглитьСумму" not in str(b.data.get("symbol")), "ОкруглитьСумму, без столбца — другой символ"),
    P("symbol_info", "root_id", "ext", {"path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl", "line": 1, "column": 10}, ROOT, lambda a, b: "др_ОкруглитьСумму" in a.text, "метод из модуля расширения"),
    P("symbol_info", "max_output_tokens", "dump", {"symbol": "Справочник.Контрагенты"}, 200, cut, "короче и с пометкой truncated", allow_refusal=True),
    P("outline", "path", "dump", {"root_id": ""}, CALLS, lambda a, b: "ЧерезПеременную" in a.text, "методы модуля Запуск"),
    P("outline", "mode", "dump", PRICES, "regions", lambda a, b: "members" not in a.data and [r["name"] for r in a.data["regions"]] == ["ПрограммныйИнтерфейс"], "только области, без методов"),
    P("outline", "root_id", "ext", {"path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl"}, ROOT, lambda a, b: [x["name"] for x in flat(a)] == ["др_ОкруглитьСумму"], "модуль расширения, а не конфигурации"),
    P("outline", "max_output_tokens", "dump", PRICES, 250, cut, "короче и с пометкой truncated", allow_refusal=True),
    P("references", "symbol", "dump", {}, "Цены.Курс", lambda a, b: a.data.get("total") == 2, "объявление и один вызов"),
    P("references", "kinds", "dump", {"symbol": "Цены.Пересчитать"}, ["declaration"], lambda a, b: [r["kind"] for r in refs(a)] == ["declaration"], "только объявление"),
    P("references", "include_declaration", "dump", {"symbol": "Цены.Пересчитать"}, False, lambda a, b: "declaration" not in [r["kind"] for r in refs(a)] and refs(a), "объявления нет"),
    P("references", "include_preview", "dump", {"symbol": "Цены.Пересчитать"}, True, lambda a, b: all("Пересчитать" in r.get("snippet", "") or "ПЕРЕСЧИТАТЬ" in r.get("snippet", "") for r in refs(a)) and "snippet" not in str(refs(b)), "у каждого вхождения строка исходника"),
    P("references", "limit", "dump", {"symbol": "Цены.Пересчитать"}, 1, lambda a, b: len(refs(a)) == 1 and a.data["total"] == b.data["total"], "одно вхождение, total прежний"),
    P("references", "path", "dump", {"line": 0, "column": 12, "root_id": ""}, CALLS, lambda a, b: a.data.get("total") == 1 and refs(a)[0]["location"]["range"]["start_line"] == 0, "объявление Прямо в первой строке"),
    P("references", "line", "dump", {"path": CALLS, "root_id": "", "column": 7}, 1, lambda a, b: a.data.get("total", 0) > 3, "вхождения Пересчитать"),
    P("references", "column", "dump", {"path": CALLS, "root_id": "", "line": 1}, 7, lambda a, b: a.data.get("total", 0) > 3 and not refs(b), "вхождения Пересчитать; без столбца в этом месте символа нет"),
    P("references", "line_content", "dump", {"path": MOD["path"], "root_id": ""}, "ОкруглитьСумму", lambda a, b: a.data.get("anchor", {}).get("mode") == "line_content" and a.data.get("total", 0) >= 2, "якорь по тексту строки"),
    P("references", "root_id", "ext", {"path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl", "line": 1, "column": 10}, ROOT, lambda a, b: "др_ОкруглитьСумму" in a.text, "метод расширения"),
    P("references", "area_path_prefix", "dump", {"symbol": "Цены.Пересчитать"}, "CommonModules/Цены", lambda a, b: refs(a) and all("/Цены/" in r["location"]["path"] for r in refs(a)) and len(refs(a)) < len(refs(b)), "вхождения только из модуля Цены"),
    P("references", "area_root_id", "ext", {"symbol": "Цены.Курс"}, ROOT, lambda a, b: refs(a) and all(r["location"]["root_id"] == ROOT for r in refs(a)), "вхождения только из расширения"),
    P("references", "anchor_root_id", "ext", {"symbol": "Цены.Курс"}, ROOT, lambda a, b: a.ok and a.data.get("outcome") == "not_found" and b.data.get("outcome") in ("resolved", "partial"), "в расширении такого объявления нет", allow_refusal=True),
    P("references", "max_files", "dump", {"symbol": "Цены.Пересчитать"}, 1, lambda a, b: a.data.get("total_is_lower_bound") is True and (a.data.get("total") or 0) < b.data["total"], "просмотрен один файл, total — нижняя оценка"),
    P("references", "max_output_tokens", "dump", {"symbol": "Цены.Пересчитать", "include_preview": True}, 500, cut, "короче и с пометкой об усечении", allow_refusal=True),
    # граф
    P("graph overview", "top", "dump", {}, 2, lambda a, b: len(a.result["top_by_centrality"]) == 2 < len(b.result["top_by_centrality"]), "2 узла в top_by_centrality"),
    P("graph node", "id", "dump", {}, "mdo/Catalog/Номенклатура", lambda a, b: a.result["node"]["qualified"] == "Справочник.Номенклатура", "узел справочника"),
    P("graph node", "detail", "dump", T, "bodies", lambda a, b: "Возврат Курс" in a.full() and "Возврат Курс" not in b.full(), "в ответе тело функции"),
    P("graph node", "max_output_tokens", "dump", {"id": "method/common/Длинный/ЗаполнитьТаблицу", "detail": "bodies"}, 300, cut, "тело урезано, стоит budget_exhausted", allow_refusal=True),
    P("graph source", "ids", "dump", {}, ["method/common/Запуск/Прямо", PRICE], lambda a, b: len(a.result["items"]) == 2 and "Цены.Пересчитать" in a.full(), "тексты двух методов"),
    P("graph source", "max_output_tokens", "dump", {"ids": ["method/common/Длинный/ЗаполнитьТаблицу"]}, 300, cut, "текст урезан, стоит budget_exhausted", allow_refusal=True),
    P("graph neighbors", "id", "dump", {}, "method/common/ОбщегоНазначения/ОкруглитьСумму", lambda a, b: "method/common/РаботаСЗаказами/РассчитатьСумму" in ids(a), "сосед — РассчитатьСумму"),
    P("graph neighbors", "dir", "dump", T, "out", lambda a, b: ids(a) == ["method/common/Цены/Курс"], "исходящая связь: Цены.Курс"),
    P("graph neighbors", "depth", "dump", {"id": "method/common/Цены/Курс"}, 2, lambda a, b: "method/common/Запуск/Прямо" in ids(a) and "method/common/Запуск/Прямо" not in ids(b), "через один шаг виден Запуск.Прямо"),
    P("graph neighbors", "detail", "dump", T, "names", lambda a, b: size(a) < size(b) and len(ids(a)) == len(ids(b)), "те же соседи без сигнатур"),
    P("graph neighbors", "edge_kinds", "dump", {"id": "mdo/Catalog/Номенклатура"}, ["query_ref"], lambda a, b: edges(a) and {e["kind"] for e in edges(a)} == {"query_ref"} and len(edges(a)) < len(edges(b)), "только связи query_ref"),
    P("graph neighbors", "provenance", "dump", {"id": "method/common/ОбщегоНазначения/ПриЗаписиСправочника"}, ["resolved"], lambda a, b: len(edges(a)) < len(edges(b)) and all(e["provenance"] == "resolved" for e in edges(a)), "без связей string_resolved"),
    P("graph neighbors", "max_nodes", "dump", T, 1, lambda a, b: len(ids(a)) == 1 and a.result["dropped_count"] == len(ids(b)) - 1, "один сосед, остальные сосчитаны в dropped_count"),
    P("graph neighbors", "call_sites", "dump", T, True, lambda a, b: all(e.get("call_sites") for e in edges(a)) and "call_sites" not in str(edges(b)), "у каждой связи место вызова"),
    P("graph neighbors", "max_call_sites", "dump", {**T, "call_sites": True}, 1, lambda a, b: all(len(e["call_sites"]) == 1 for e in edges(a)) and max(len(e["call_sites"]) for e in edges(b)) == 2, "по одному месту на связь"),
    P("graph neighbors", "max_output_tokens", "dump", {"id": "method/common/Длинный/ЗаполнитьТаблицу", "detail": "bodies", "dir": "both"}, 300, cut, "тела урезаны, стоит budget_exhausted", allow_refusal=True),
    P("graph callers", "id", "dump", {}, "method/common/Цены/Курс", lambda a, b: ids(a) == [PRICE], "вызывает только Пересчитать"),
    P("graph callers", "max_nodes", "dump", T, 1, lambda a, b: len(ids(a)) == 1 and a.result["dropped_count"] == len(ids(b)) - 1, "один вызывающий, остальные в dropped_count"),
    P("graph callers", "call_sites", "dump", T, True, lambda a, b: a.ok and edges(a) and all(e.get("call_sites") for e in edges(a)) and "call_sites" not in str(edges(b)), "у каждой связи место вызова"),
    P("graph callers", "max_call_sites", "dump", {**T, "call_sites": True}, 1, lambda a, b: a.ok and edges(a) and all(len(e["call_sites"]) == 1 for e in edges(a)) and max(len(e["call_sites"]) for e in edges(b)) == 2, "по одному месту на связь"),
    P("graph callers", "detail", "dump", T, "names", lambda a, b: a.ok and size(a) < size(b) and len(ids(a)) == len(ids(b)), "те же методы без сигнатур"),
    P("graph callers", "edge_kinds", "dump", {"id": "method/common/РаботаСЗаказами/ОбработатьЗаказ"}, ["event_subscription"], lambda a, b: a.ok and not edges(a) and edges(b), "обычные вызовы отброшены"),
    P("graph callers", "provenance", "dump", {"id": "method/common/ОбщегоНазначения/ПриЗаписиСправочника"}, ["resolved"], lambda a, b: a.ok and not edges(a) and edges(b), "связи по строковым именам отброшены"),
    P("graph callees", "id", "dump", {}, PRICE, lambda a, b: ids(a) == ["method/common/Цены/Курс"], "вызывается Цены.Курс"),
    P("graph callees", "edge_kinds", "dump", {"id": "method/common/РаботаСЗаказами/ОбработатьЗаказ"}, ["query_ref"], lambda a, b: "mdo/Catalog/Номенклатура" in ids(a) and {e["kind"] for e in edges(a)} == {"query_ref"} and len(ids(b)) > len(ids(a)), "только таблица из запроса"),
    P("graph callees", "max_nodes", "dump", {"id": "method/common/РаботаСЗаказами/ОбработатьЗаказ"}, 1, lambda a, b: len(ids(a)) == 1 and a.result["dropped_count"] == len(ids(b)) - 1, "один узел, остальные в dropped_count"),
    P("graph callees", "call_sites", "dump", {"id": "method/common/Запуск/ДваРаза"}, True, lambda a, b: [e.get("call_sites_total") for e in edges(a)] == [2], "два места вызова"),
    P("graph callees", "detail", "dump", {"id": "method/common/Запуск/ДваРаза"}, "names", lambda a, b: a.ok and size(a) < size(b) and ids(a) == ids(b), "те же методы без сигнатур"),
    P("graph callees", "max_call_sites", "dump", {"id": "method/common/Запуск/ДваРаза", "call_sites": True}, 1, lambda a, b: len(edges(a)[0]["call_sites"]) == 1 and edges(a)[0].get("call_sites_truncated"), "одно место и call_sites_truncated"),
    P("graph callees", "provenance", "dump", {"id": "method/common/РаботаСЗаказами/ОбработатьЗаказ"}, ["resolved"], lambda a, b: edges(a) and all(e["provenance"] == "resolved" for e in edges(a)), "только связи resolved"),
    P("graph callers", "max_output_tokens", "dump", {**T, "detail": "bodies"}, 60, cut, "тела урезаны, стоит budget_exhausted", allow_refusal=True),
    P("graph callees", "max_output_tokens", "dump", {"id": "method/common/Запуск/ДваРаза", "detail": "bodies"}, 20, cut, "тела урезаны, стоит budget_exhausted", allow_refusal=True),
    P("graph resolve", "query", "dump", {}, "Номенклатура", lambda a, b: "mdo/Catalog/Номенклатура" in [c.get("id") for c in cands(a)], "кандидат mdo/Catalog/Номенклатура"),
    P("graph resolve", "top", "dump", {"query": "Сумма"}, 1, lambda a, b: len(cands(a)) == 1 and a.result["truncated"] is True and len(cands(b)) > 1, "один кандидат и truncated"),
    # метаданные
    P("metadata info", "mode", "dump", {}, "infobase", lambda a, b: a.refuses("infobase"), "отказ: info читается только из исходников", allow_refusal=True),
    P("metadata info", "max_output_tokens", "dump", {}, 60, cut, "короче или отказ budget_too_small", allow_refusal=True),
    P("metadata tree", "filter", "dump", {}, "Документ", lambda a, b: "Оплата" in a.text and "ЗаказПокупателя" in a.text and "Номенклатура" not in a.text, "список двух документов"),
    P("metadata tree", "max_output_tokens", "dump", {}, 100, cut, "короче и с пометкой об усечении", allow_refusal=True),
    P("metadata tree", "mode", "live", LIVE, "source", lambda a, b: "Всего объектов" in a.text and a.body is None and not b.ok, "дерево из исходников, в базу ничего не ушло"),
    P("metadata tree", "connection", "live", {"meta_type": "Справочники", "mode": "infobase"}, "ok", lambda a, b: a.body is not None and "Номенклатура" in a.text and not b.ok, "запрос ушёл в выбранную базу"),
    P("metadata tree", "meta_type", "live", {"mode": "infobase", **LIVE}, "Документы", lambda a, b: "Оплата" in a.text and b.refuses("meta_type"), "документы из базы"),
    P("metadata tree", "name_mask", "live", {"mode": "infobase", "meta_type": "Справочники", **LIVE}, "догов", lambda a, b: a.body["name_mask"] == "догов" and "Договоры" in a.text and "Склады" not in a.text, "только Договоры"),
    P("metadata tree", "max_items", "live", {"mode": "infobase", "meta_type": "Справочники", **LIVE}, 2, lambda a, b: a.body["limit"] == 2 and a.data["returned"] == 2, "2 объекта"),
    P("metadata object", "object_type", "dump", {"object_name": "Хозрасчетный"}, "ПланСчетов", lambda a, b: "ПланСчетов.Хозрасчетный" in a.text, "план счетов, а не регистр"),
    P("metadata object", "object_name", "dump", {"object_type": "Документ"}, "Оплата", lambda a, b: "Документ.Оплата" in a.text, "документ Оплата"),
    P("metadata object", "mode", "live", {"object_type": "Справочник", "object_name": "Договоры", **LIVE}, "source", lambda a, b: a.ok and a.body is None and "Сумма" in a.text and b.body is not None, "карточка из исходников, в базу ничего не ушло"),
    P("metadata object", "connection", "live", {"object_type": "Справочники", "object_name": "Договоры", "mode": "infobase"}, "ok", lambda a, b: a.body is not None and a.body["name"] == "Договоры" and not b.ok, "запрос ушёл в выбранную базу"),
    P("metadata object", "predefined_code", "dump", {"object_type": "ПланСчетов", "object_name": "Хозрасчетный"}, "41", lambda a, b: "Товары" in a.text and "Касса" not in a.text and "Касса" in b.full(), "только счёт 41"),
    P("metadata object", "root_id", "ext", {"object_type": "Role", "object_name": "Менеджер"}, "Доработки", lambda a, b: b.ok and a.refuses("Доработки"), "роль ищется в расширении, там её нет", allow_refusal=True),
    P("metadata object", "max_output_tokens", "dump", ORDER, 300, cut, "короче или пометка об усечении", allow_refusal=True),
    P("metadata form", "object_type", "dump", {"object_name": "Контрагенты"}, "Справочник", lambda a, b: "ФормаВыбора" in a.text, "формы справочника"),
    P("metadata form", "object_name", "dump", {"object_type": "Справочник"}, "Контрагенты", lambda a, b: "ФормаВыбора" in a.text, "формы контрагентов"),
    P("metadata form", "form_name", "dump", ORDER, "ФормаДокумента", lambda a, b: "КонтрагентПриИзменении" in a.text and "КонтрагентПриИзменении" not in b.text, "состав формы документа"),
    P("metadata form", "root_id", "ext", {**ORDER, "form_name": "др_Форма"}, "Доработки", lambda a, b: "др_Поле" in a.text and "др_Поле" not in b.text, "форма расширения"),
    P("metadata form", "mode", "dump", ORDER, "infobase", lambda a, b: a.refuses("infobase"), "отказ: формы читаются из исходников", allow_refusal=True),
    P("metadata form", "max_output_tokens", "dump", {**ORDER, "form_name": "ФормаДокумента", }, 60, lambda a, b: budget_refusal(a) or (a.ok and not a.soft and size(a) < size(b)), "короче", allow_refusal=True),
    P("metadata template", "object_type", "dump", {"object_name": "АнализПродаж"}, "Отчет", lambda a, b: "ОсновнаяСхема" in a.text, "макет отчёта"),
    P("metadata template", "object_name", "dump", {"object_type": "Отчет"}, "АнализПродаж", lambda a, b: "ОсновнаяСхема" in a.text, "макет этого отчёта"),
    P("metadata template", "template_name", "dump", {"object_type": "Отчет", "object_name": "АнализПродаж"}, "ОсновнаяСхема", lambda a, b: "ВЫБРАТЬ Т.Ссылка КАК Номенклатура" in a.text, "текст запроса схемы"),
    P("metadata template", "root_id", "ext", {"object_type": "Отчет", "object_name": "АнализПродаж"}, "Нет", lambda a, b: a.refuses("Нет", "root"), "отказ: такого корня нет", allow_refusal=True),
    P("metadata template", "mode", "dump", {"object_type": "Отчет", "object_name": "АнализПродаж"}, "infobase", lambda a, b: a.refuses("infobase"), "отказ: макеты читаются из исходников", allow_refusal=True),
    P("metadata template", "max_output_tokens", "dump", {"object_type": "Отчет", "object_name": "АнализПродаж", "template_name": "ОсновнаяСхема"}, 150, lambda a, b: budget_refusal(a) or (a.ok and not a.soft and size(a) < size(b)), "короче", allow_refusal=True),
    # диагностики
    P("diagnostics file", "path", "dump", {"root_id": ""}, MOD["path"], lambda a, b: codes(a) and all(f["location"]["path"] == MOD["path"] for f in a.result["findings"]), "находки этого файла"),
    P("diagnostics file", "root_id", "ext", {"path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl"}, ROOT, lambda a, b: "Доработки" in a.full() and a.norm() != b.norm(), "файл расширения"),
    P("diagnostics file", "codes", "dump", MOD, ["MissingParameterDescription"], lambda a, b: set(codes(a)) == {"MissingParameterDescription"} < set(codes(b)), "только это правило"),
    P("diagnostics file", "min_severity", "dump", MOD, "hint", lambda a, b: len(codes(a)) > len(codes(b)), "добавились подсказки"),
    P("diagnostics file", "max_findings", "dump", MOD, 1, lambda a, b: len(codes(a)) == 1 < len(codes(b)) and a.result["truncated"] is True, "одна находка и truncated"),
    P("diagnostics file", "range_start", "dump", MOD, 15, lambda a, b: a.ok and codes(b) and all(f["location"]["range"]["start_line"] >= 15 for f in a.result["findings"]) and len(codes(a)) < len(codes(b)), "находки не выше 16-й строки"),
    P("diagnostics file", "range_end", "dump", MOD, 3, lambda a, b: a.ok and codes(b) and all(f["location"]["range"]["start_line"] <= 3 for f in a.result["findings"]) and len(codes(a)) < len(codes(b)), "находки не ниже 4-й строки"),
    P("diagnostics file", "detail", "dump", MOD, "detailed", lambda a, b: size(a) > size(b), "находки подробнее"),
    P("diagnostics file", "max_output_tokens", "dump", {**MOD, "min_severity": "hint", "detail": "detailed"}, 700, cut, "меньше находок и budget_exhausted", allow_refusal=True),
    P("diagnostics snippet", "code", "dump", {}, SELF, lambda a, b: "SelfAssign" in codes(a), "находка SelfAssign"),
    P("diagnostics snippet", "code_kind", "dump", {"code": SELF}, "module", lambda a, b: a.result["context"]["code_kind"] == "module" and b.result["context"]["code_kind"] == "statements", "текст разобран как модуль"),
    P("diagnostics snippet", "path", "dump", {"code": "А = Объект;\nСообщить(А);"}, "src/cf/Documents/ЗаказПокупателя/Forms/ФормаДокумента/Ext/Form/Module.bsl", lambda a, b: "ФормаДокумента" in a.result["context"]["path"], "проверка внутри модуля формы"),
    P("diagnostics snippet", "root_id", "ext", {"code": SELF, "path": "CommonModules/ОбщегоНазначения/Ext/Module.bsl"}, ROOT, lambda a, b: "Доработки" in str(a.result.get("context")), "проверка внутри модуля расширения"),
    P("diagnostics snippet", "environment", "dump", {"code": SELF}, "client", lambda a, b: a.result.get("context", {}).get("environment") == "client" or bool(a.soft) or a.kind == "refusal", "клиентский модуль или сообщение, что его нет", allow_refusal=True),
    P("diagnostics snippet", "known_variables", "dump", {"code": SELF + "\nРезультат.Вставить(\"а\", 1);"}, ["Результат"], lambda a, b: a.ok and first(a) == first(b) != [] and len(codes(a)) < len(codes(b)), "Результат не считается неизвестным, а находка в первой строке на месте"),
    P("diagnostics snippet", "codes", "dump", {"code": SELF}, ["LineLength"], lambda a, b: a.ok and not codes(a) and codes(b), "других правил нет"),
    P("diagnostics snippet", "min_severity", "dump", {"code": "а=1;Сообщить(а)"}, "hint", lambda a, b: len(codes(a)) > len(codes(b)), "добавились подсказки"),
    P("diagnostics snippet", "max_findings", "dump", {"code": "А = А;\nБ = Б;"}, 1, lambda a, b: len(codes(a)) == 1 < len(codes(b)), "одна находка"),
    P("diagnostics snippet", "detail", "dump", {"code": SELF}, "detailed", lambda a, b: size(a) > size(b), "находка подробнее"),
    P("diagnostics snippet", "max_output_tokens", "dump", {"code": "А = А;\n" * 40}, 700, cut, "меньше находок и budget_exhausted", allow_refusal=True),
    P("diagnostics workspace", "max_files", "dump", {}, 1, lambda a, b: len(a.result["aggregates"]) < len(b.result["aggregates"]) and a.data["freshness"]["completeness"]["status"] == "partial", "просмотрен один файл, ответ неполный"),
    P("diagnostics workspace", "max_output_tokens", "dump", {}, 400, cut, "короче и budget_exhausted", allow_refusal=True),
    P("diagnostics catalog", "codes", "dump", {}, ["SelfAssign"], lambda a, b: a.data["count"] == 1 and b.data["count"] > 100, "одно правило"),
    P("diagnostics catalog", "locale", "dump", {"codes": ["SelfAssign"]}, "en", lambda a, b: a.data["entries"][0]["title"].isascii() and not b.data["entries"][0]["title"].isascii(), "заголовок по-английски"),
    P("diagnostics catalog", "max_output_tokens", "dump", {}, 400, cut, "меньше правил и budget_exhausted", allow_refusal=True),
    # запросы и живая база
    P("query validate", "query", "dump", {}, "ВЫБРАТЬ 1 КАК А ИЗ", lambda a, b: "QueryParseError" in a.text, "ошибка разбора QueryParseError"),
    P("query validate", "root_id", "ext", {"query": SELECT}, ROOT, lambda a, b: ROOT in str(a.sc["context"]) and ROOT not in str(b.sc["context"]), "проверка в контексте расширения"),
    P("query validate", "connection", "live", {"query": SELECT}, "ok", lambda a, b: a.body == {"query": SELECT} and "платформ" in a.text, "вдобавок проверка платформой"),
    P("query validate", "max_output_tokens", "dump", {"query": "ВЫБРАТЬ " + ", ".join(f"Поле{i}" for i in range(60)) + " ИЗ Справочник.Номенклатура"}, 300, cut, "меньше замечаний и пометка", allow_refusal=True),
    P("query execute", "query", "live", LIVE, SELECT, lambda a, b: a.body["query"] == SELECT and "Кресло" in a.text, "запрос ушёл в базу, строки показаны"),
    P("query execute", "connection", "live", {"query": SELECT}, "ok", lambda a, b: a.body["query"] == SELECT and not b.ok, "запрос ушёл в выбранную базу"),
    P("query execute", "limit", "live", {"query": SELECT, **LIVE}, 1, lambda a, b: a.body["limit"] == 1 and "Стол" not in a.text and "усеч" in a.text, "одна строка и пометка об усечении"),
    P("query execute", "parameters", "live", {"query": SELECT, **LIVE}, {"Склад": "Главный", "Число": 5}, lambda a, b: a.body.get("parameters") == {"Склад": "Главный", "Число": 5} and "parameters" not in b.body, "параметры ушли в базу"),
    P("query execute", "max_output_tokens", "live", {"query": SELECT, **LIVE}, 40, cut, "строки урезаны, об этом сказано", allow_refusal=True),
    P("execute check", "code", "live", LIVE, "А = = 1;", lambda a, b: a.ok and "Ожидается выражение" in a.text and a.body == {"code": "А = = 1;"}, "ошибка синтаксиса из базы", allow_refusal=True),
    P("execute check", "connection", "live", {"code": "А = 1;"}, "ok", lambda a, b: a.body == {"code": "А = 1;"} and not b.ok, "код ушёл в выбранную базу"),
    P("execute check", "input_kind", "live", {"code": "А = 1;", **LIVE}, "module", lambda a, b: a.ok and a.data.get("status") == "unsupported" and a.body is None, "без исполнителя — статус unsupported, в базу ничего не ушло", allow_refusal=True),
    P("execute check", "module_type", "live", {"code": "А = 1;", **LIVE}, "common_module", lambda a, b: a.refuses("module_type") or a.refuses("unknown variant"), "отказ: параметр только для полного модуля", allow_refusal=True),
    P("execute check", "context", "live", {"code": "А = 1;", **LIVE}, {"kind": "server"}, lambda a, b: a.kind in ("refusal", "protocol"), "отказ: параметр только для полного модуля", allow_refusal=True),
    P("execute check", "max_output_tokens", "live", {"code": "А = = 1;", **LIVE}, 5, lambda a, b: a.ok and "усеч" in a.text and "усеч" not in b.text, "короче или пометка об усечении", allow_refusal=True),
    P("execute run", "code", "live", LIVE, "ВызватьИсключение 1;", lambda a, b: "сбой в коде" in a.text and a.kind == "refusal", "ошибка исполнения из базы", allow_refusal=True),
    P("execute run", "connection", "live", {"code": "А = 1;"}, "readonly", lambda a, b: a.refuses("disabled", "запрещ") and a.body is None, "отказ: у этой базы выполнение запрещено, в базу ничего не ушло", allow_refusal=True),
    P("execute run", "max_output_tokens", "live", {"code": "А = 1;", **LIVE}, 30, cut, "короче и truncated", allow_refusal=True),
    P("execute eval", "code", "live", LIVE, "6 * 7", lambda a, b: a.body == {"expression": "6 * 7"} and "42" in a.text, "результат 42"),
    P("execute eval", "connection", "live", {"code": "6 * 7"}, "readonly", lambda a, b: a.refuses("disabled", "запрещ") and a.body is None, "отказ: у этой базы вычисление запрещено", allow_refusal=True),
    P("execute eval", "max_output_tokens", "live", {"code": "ДлинноеЗначение", **LIVE}, 60, lambda a, b: a.ok and size(a) < size(b), "короче или пометка об усечении"),
    P("event_log", "connection", "live", {}, "ok", lambda a, b: a.body is not None and not b.ok, "запрос ушёл в выбранную базу"),
    P("event_log", "level", "live", LIVE, "Ошибка", lambda a, b: a.body["level"] == "Ошибка" and a.data["returned"] == 1, "одна запись с ошибкой"),
    P("event_log", "user", "live", LIVE, "Кассир", lambda a, b: a.body["user"] == "Кассир" and a.data["returned"] == 1, "записи кассира"),
    P("event_log", "event", "live", LIVE, "Обмен.Ошибка", lambda a, b: a.body["event"] == "Обмен.Ошибка" and a.data["returned"] == 1, "записи этого события"),
    P("event_log", "metadata", "live", LIVE, "Документ.ЗаказПокупателя", lambda a, b: a.body["metadata"] == "Документ.ЗаказПокупателя" and a.data["returned"] == 1, "одна запись об этом документе"),
    P("event_log", "contains", "live", LIVE, "не найден", lambda a, b: a.body["contains"] == "не найден" and a.data["returned"] == 1, "запись с этим текстом"),
    P("event_log", "date_from", "live", LIVE, "2026-07-05T00:00:00", lambda a, b: a.body["date_from"] == "2026-07-05T00:00:00" and a.data["returned"] == 2, "записи с 5 июля"),
    P("event_log", "date_to", "live", LIVE, "2026-07-04T23:59:59", lambda a, b: a.body["date_to"] == "2026-07-04T23:59:59" and a.data["returned"] == 1, "записи по 4 июля"),
    P("event_log", "limit", "live", LIVE, 1, lambda a, b: a.body["limit"] == 1 and a.data["returned"] == 1 and a.data["truncated"] is True, "одна запись и truncated"),
    P("event_log", "max_output_tokens", "live", LIVE, 60, lambda a, b: budget_refusal(a) or a.ok and not a.soft and a.data["returned"] < b.data["returned"] and marked(a, drop=("rows", "columns")), "меньше записей и пометка об усечении", allow_refusal=True),
]


def value(lab: Any, e: P) -> Any:
    """Идентификатор справки меняется от версии к версии, поэтому берётся из ответа list_platform."""
    if e.value == "@СтрНайти":
        items = lab.call("dump", "search list_platform", {"name": "СтрНайти"}).data.get("items") or lab.call("dump", "search list_platform", {"name": "СтрНайти"}).data.get("hits") or []
        return next((i.get("reference_id") for i in items if "СтрНайти" in str(i.get("name") or i)), "нет")
    return e.value
