"""Строки списков: каждая обязана быть из эталона, встречаться один раз, с заполненными полями и верным счётом.

Остальные проверки ищут в ответе нужное и чужую строку рядом с верной не замечают. Здесь наоборот: про каждую строку
известно, откуда она. Источник правды - файлы проекта, которые собрал сканер, и ответы поддельной базы.
Что из эталона не следует (состав справки платформы, полный список находок), проверено на повторы, пустые поля и счёт.
Поле, которого сканер не знает, не проверяется. Ошибки прошлых версий, которые здесь терпят, разбирает отдельная проверка.
"""

from __future__ import annotations

import functools
import copy
import html
import json
import re
from collections import Counter
from typing import Any, Iterable
from xml.etree import ElementTree

from . import fake1c, model as m, stands
from .bsltext import areas, methods, strip
from .effects import ROOT
from .lab import Answer, Lab

# Известные списки и объекты ответов и поля, которые в них пустыми не бывают
_NODE = "id kind name module qualified signature"
FILLED: dict[str, set[str]] = {k: set(v.split()) for k, v in {
    **dict.fromkeys("result object form read_properties rights usages lookup range location container default completeness directives dispatch tags roots source_roots origins source_origins".split(), ""),
    **dict.fromkeys("child_subsystems content dropped unknown_codes module_structure_omitted_codes metadata_incomplete_reasons incomplete_reasons property_types".split(), ""),
    **dict.fromkeys("contexts contexts_checked contexts_required examples see_also iterable_element_types actions edge_kinds node_kinds provenance severities".split(), ""),
    **dict.fromkeys("node root nodes top_by_centrality".split(), _NODE), "identity": "name uuid",
    **dict.fromkeys("attributes tabular_sections enum_values predefined_items".split(), "name uuid type origin type_origin"),
    **dict.fromkeys("dimensions resources params regions Реквизиты СтандартныеРеквизиты Измерения Ресурсы ТабличныеЧасти".split(), "name kind synonym type"),
    "predefined_accounts": "name code description account_type uuid", "exchange_plan_content": "metadata auto_record", "objects": "object", "elements": "kind name origin", "bindings": "event origin owner_kind procedure",
    "members": "kind name member_kind origin type", "type_variants": "presentation resolution", "definitions": "role", "definition": "path", "top_modules": "module", "edges": "from to kind provenance", "call_sites": "path",
    "candidates": "category display id match provider", "address": "graph_id symbol", "providers": "provider state", "references": "kind snippet", "files": "", "anchor": "graph_id mode",
    "hits": "graph_id kind modality path snippet symbol name reference_id", "items": "kind name reference_id id full_name synonym", "messages": "text", "reasons": "code path",
    "findings": "code graph_id message severity internal_severity", "standards": "url", "fix": "label", "aggregates": "code severity", "entries": "clean_code_attribute code default_severity title type", "results": "backend status error",
    "diagnostics": "code message severity", "errors": "message", "issues": "message", "function": "name english_name", "matches": "english_name min_version name owner_type", "methods": "id english_name min_version name",
    "properties": "english_name min_version name", "constructors": "english_name name owner_type return_type", "parameters": "name parameter_type"}.items()}
REF, YES = "@", "Булево"
STANDARD_TYPES = {"Ссылка": REF, "Родитель": REF, "ПометкаУдаления": YES, "ЭтоГруппа": YES, "Предопределенный": YES, "ИмяПредопределенныхДанных": "Строка", "Проведен": YES, "Дата": "ДатаВремя", "Период": "ДатаВремя", "Активность": YES, "Порядок": "Строка",
                  "Вид": "ВидСчета", "Забалансовый": YES, "ТипЗначения": "ОписаниеТипов", "ЭтотУзел": YES, "Стартован": YES, "Завершен": YES, "Выполнена": YES, "Предопределенное": YES, "ТолькоОбороты": YES}
# Стандартные реквизиты, которые выгружает платформа. С вопросом - те, которых в ответе может не быть, остальные обязаны быть
_PREDEFINED, _REGISTER = "Ссылка ПометкаУдаления Код Наименование Предопределенный ИмяПредопределенныхДанных", "Период? Регистратор? НомерСтроки? Активность?"
_STANDARD = {k: v.split() for k, v in {
    "Catalog": _PREDEFINED + " Владелец? Родитель? ЭтоГруппа?", "ChartOfAccounts": _PREDEFINED + " Родитель Порядок Вид Забалансовый", "ChartOfCharacteristicTypes": _PREDEFINED + " Родитель? ЭтоГруппа? ТипЗначения",
    "ChartOfCalculationTypes": _PREDEFINED + " ПериодДействияБазовый?", "ExchangePlan": "Ссылка ПометкаУдаления Код Наименование НомерОтправленного? НомерПринятого? ЭтотУзел ДатаОбмена?",
    "Document": "Ссылка ПометкаУдаления Номер Дата Проведен", "DocumentJournal": "Ссылка? ПометкаУдаления? Номер? Дата? Проведен? Тип?", "Enum": "Ссылка? Порядок?",
    "BusinessProcess": "Ссылка ПометкаУдаления Номер Дата Стартован Завершен ВедущаяЗадача", "Task": "Ссылка ПометкаУдаления Номер Дата Наименование? Выполнена БизнесПроцесс ТочкаМаршрута",
    "InformationRegister": _REGISTER, "AccumulationRegister": _REGISTER.replace("?", "") + " ВидДвижения?", "AccountingRegister": _REGISTER + " ВидДвижения? Счет? СчетДт? СчетКт? УточнениеПериода?",
    "CalculationRegister": _REGISTER + " ВидРасчета? ПериодРегистрации? ПериодДействия? ПериодДействияНачало? ПериодДействияКонец? БазовыйПериодНачало? БазовыйПериодКонец? Сторно?"}.items()}
STANDARD = {k: {n.rstrip("?") for n in v} for k, v in _STANDARD.items()}
SURE = {k: {n for n in v if n[-1] != "?"} for k, v in _STANDARD.items()}
EXTRA = {"ExchangePlan": {"Предопределенный", "ИмяПредопределенныхДанных"}}  # их у планов обмена нет, но 0.4.10 их показывает: об этом говорят card.exchange_plan.standard и symbol.exchange_plan.standard
STANDARD_TABS = {"ChartOfAccounts": ("ВидыСубконто", {"ВидСубконто", "Предопределенное", "ТолькоОбороты", "НомерСтроки"})}
# Дочерние узлы объекта: раздел карточки, поле structuredContent, вид в symbol_info
PARTS = {"Attribute": ("Реквизиты", "attributes"), "Dimension": ("Измерения", "dimensions"), "Resource": ("Ресурсы", "resources"), "EnumValue": ("Значения перечисления", "enum_values"), "AccountingFlag": ("Реквизиты", "attributes"), "AddressingAttribute": ("Реквизиты", "attributes")}
FOLDERS = {k.folder: k for k in m.KINDS.values()}
MODULES = {"ObjectModule": "object", "ValueManagerModule": "object", "ManagerModule": "manager", "RecordSetModule": "recordset"}
TITLES = {"ObjectModule": "МодульОбъекта", "ValueManagerModule": "МодульМенеджераЗначения", "ManagerModule": "МодульМенеджера", "RecordSetModule": "МодульНабораЗаписей"}
NODES = {"form_attr": "form_attribute", "ts_attr": "attribute"}  # приставка узла → его вид, если они разные
KINDS = {str(n).casefold(): (f"/{k.en}/".casefold(), f"{k.folder}/".casefold()) for k in m.KINDS.values() for n in (k.ru, k.many, k.en)}  # как вид назван в id и в пути файла
CATEGORIES = {"method": "module_method", "mdo": "metadata_object", "form_item": "form", "form_attr": "form", **dict.fromkeys(("attribute", "ts_attr", "tabular_section"), "metadata_member")}
DRAWN, UNDRAWN = {"Document", "CommonForm"}, {"Bot", "ScheduledJob"}  # формы 0.4.10 рисует в графе только у этих видов, а этих объектов в нём нет: такие связи могут быть, а могут не быть
SURE_LINKS = {"contains", "data_binding", "event_subscription", "subsystem_membership", "register_records", "role_reference"}  # эти связи следуют из XML, других быть не может
DIRECTIVES = {"НаСервере": "at_server", "НаКлиенте": "at_client", "Вместо": "instead"}
PROCEED = "ПродолжитьВызов|ProceedWithCall"
PROVENANCE = {"resolved", "inferred", "string_resolved", "visibility_blocked", "unresolved"}
PREFIXES = {"module", "method", "mdo", "attribute", "ts_attr", "tabular_section", "form", "form_item", "form_attr"}
FIRST = {"search search_code": 10, "search find_docs": 10, "graph overview": 20, "graph resolve": 20, "references": 50, "symbol_info": 20}  # сколько строк приходит, если предела не просили
SHORTENED, ROOMY = "(?i)усеч|(урезан|обрезан)(?=.*(max_|limit))|не (помещ|вошл|вместил)", 8000  # столько знаков помещается в ответ и без max_output_tokens: по умолчанию предел 6000 токенов
HOOKED = {"mdo": {"call", "scheduled_job"}, "method": {"call", "weaving", "intercept"}}  # как может быть названа связь задания и перехватчика с их методом
HEADS = {"Реквизиты", "Измерения", "Ресурсы", "Значения перечисления", "Предопределённые элементы", "Операции", "Каналы"}  # разделы карточки, состав которых известен
ENGLISH = {"Number": "Число", "String": "Строка", "Boolean": YES, "Date": "ДатаВремя", "DateTime": "ДатаВремя", "ValueTable": "ТаблицаЗначений", **{e: k.ru for k in m.KINDS.values() for e in (k.en, k.en + "Ref")}}
UNMARKED = {"HTTPService", "WebService", "IntegrationService", "ScheduledJob", "EventSubscription", "DefinedType", "Role", "ExternalDataSource", "CommonForm", "CommonTemplate", "DocumentJournal", "SessionParameter", "CommandGroup", "CommonAttribute",
            "FilterCriterion", "SettingsStorage", "StyleItem", "Style", "Language", "XDTOPackage", "WSReference", "FunctionalOptionsParameter", "DocumentNumerator", "Sequence", "Bot"}  # заимствован ли такой объект, программа не знает и пишет Unknown
OWNED = re.compile(r"\b((?:module|method)/)ext/([^/\s\"\\]+)/([^\s\"\\`,)]+)")  # узел расширения после 0.4.10: method/ext/<расширение>/common/…
PART = re.compile(r" \(часть \d+\)$")  # длинный метод разбит при индексации, об этом говорит search.long_method


def method(module: str, name: str) -> str:
    return f"method/{module}{'::' if module.startswith('file/') else '/'}{name}"


def bare(i: str) -> str:
    """Узел без «(часть N)»; вложенная подсистема - без пути к ней: сейчас он не показан, а может быть."""
    return re.sub(r"^mdo/Subsystem/.*[/.]", "mdo/Subsystem/", PART.sub("", i))


def tag(x: ElementTree.Element) -> str:
    return x.tag.rpartition("}")[2]


def kids(x: ElementTree.Element | None, *path: str) -> list[ElementTree.Element]:
    """Узлы по именам без пространств имён."""
    found = [x] if x is not None else []
    for p in path:
        found = [c for f in found for c in f if tag(c) == p]
    return found


def value(x: ElementTree.Element | None, *path: str) -> str:
    return next((c.text or "" for c in kids(x, *path)), "")


def type_of(x: ElementTree.Element, name: str = "Type") -> str:
    """Тип из XML так, как его пишет программа."""
    out = []
    for t in (c.text or "" for c in kids(x, name, "Type")):
        ref = re.fullmatch(r"\w+:(\w+?)(?:Ref|Object)\.(\w+)", t)
        out.append(f"{m.KINDS[ref[1]].ru}.{ref[2]}" if ref else {"xs:string": f"Строка({value(x, 'Type', 'StringQualifiers', 'Length')})".replace("()", ""), "xs:boolean": YES, "xs:dateTime": "ДатаВремя", "v8:ValueTable": "ТаблицаЗначений",
                   "xs:decimal": f"Число({value(x, 'Type', 'NumberQualifiers', 'Digits')}, {value(x, 'Type', 'NumberQualifiers', 'FractionDigits')})".replace("Число(, )", "")}.get(t, ""))
    return "; ".join(out)


class Thing:
    """Объект из выгрузки: состав по разделам карточки."""

    def __init__(self, kind: str, name: str):
        self.kind, self.name, self.full = kind, name, f"{m.KINDS[kind].ru}.{name}"
        self.parts: dict[str, dict[str, str | None]] = {}  # раздел → имя → тип
        self.tabs: dict[str, dict[str, str | None]] = {}
        self.rows: dict[str, list[list[str]]] = {}  # таблицы особых карточек
        self.lists: dict[str, list[str]] = {}
        self.synonyms: dict[str, str] = {}
        self.must: set[tuple[str, str]] = set()  # (раздел, имя) из последнего слоя: карточка объекта с доработкой показывает только её
        self.lengths: dict[str, str] = {}  # тип кода, номера и наименования
        self.uuids: dict[str, str] = {}  # путь части объекта → uuid
        self.latest: set[str] = set()  # эти пути в последнем слое
        self.uuid = ""
        self.text = ""  # все XML объекта подряд

    def standard(self, name: str, tab: str = "") -> bool:
        own = STANDARD_TABS.get(self.kind, ("", set()))
        return name in (own[1] if tab and tab == own[0] else {"НомерСтроки"} if tab else STANDARD.get(self.kind, set()) | EXTRA.get(self.kind, set()))

    def fits(self, name: str, shown: str | None, rows: dict[str, str | None], tab: str = "") -> bool:
        """Есть ли такая строка: имя из эталона и тип тот же. Тип, которого эталон не задаёт, не сверяется."""
        want = rows.get(name) if name in rows else (STANDARD_TYPES | self.lengths).get(name) if self.standard(name, tab) else "нет"
        return want != "нет" and (not want or shown is None or shown == (self.full if want == REF else want))


class World:
    """Проект одного стенда: файлы, объекты, модули, узлы графа. layers: (root_id, {путь: текст})."""

    def __init__(self, *layers: tuple[str, dict[str, Any]]):
        self.texts: dict[tuple[str, str], str] = {}
        self.methods: dict[tuple[str, str], list[dict]] = {}
        self.things: dict[tuple[str, str], Thing] = {}
        self.forms: dict[tuple[str, str], dict[str, ElementTree.Element]] = {}  # (вид, объект) → форма → XML
        self.main: set[tuple[str, ...]] = set()  # объекты и формы самой конфигурации, без расширений
        self.layers: dict[str, dict[tuple[str, str], bool]] = {}  # расширение → его объекты: заимствован ли
        self.hooks: dict[tuple[str, str], int] = {}  # (перехватчик или регламентное задание, метод) → сколько раз он его зовёт. В ответе эта связь может быть, а может не быть
        self.templates: dict[tuple[str, str], list[str]] = {}
        self.ids: set[str] = set()
        self.bodies: dict[str, tuple[str, str]] = {}  # узел метода → текст, он же без строк и комментариев
        self.facts: dict[str, list[dict]] = {}  # узел → что о нём должно быть в ответе; у метода из двух слоёв вариантов два
        self.links: dict[tuple[str, str, str], tuple[str, bool]] = {}  # (вид, откуда, куда) → (provenance, обязана ли быть в ответе)
        self.sites: dict[str, list[tuple[tuple[str, str], list[int], str, bool]]] = {}  # узел метода → его объявления и вызовы: (файл, место, вид, обязано ли быть)
        self.owners: dict[tuple[str, str], str] = {}  # файл модуля → ключ его узлов
        self.bom: set[tuple[str, str]] = set()
        self.uuids: set[str] = set()
        self.roots = ["", *(root.split("/")[-1] for root, _ in layers if root)]
        for root, files in layers:
            for path, raw in files.items():
                text = (raw.decode("cp1251" if "1251" in path else "utf-8") if isinstance(raw, bytes) else raw).replace("\r\n", "\n")
                self.bom |= {(root, path)} if text.startswith("\ufeff") else set()
                text = self.texts[root, path] = text.lstrip("\ufeff")
                self.module(root, path, text) if path.endswith(".bsl") else self.xml(root, path, text) if path.endswith(".xml") else None
        self.words = {"common", "file", *MODULES.values(), *(n for k in m.KINDS.values() for n in (k.en, k.ru)), *(n for v in STANDARD.values() for n in v)}
        self.words |= {w for (_, path), text in self.texts.items() for w in re.findall(r"\w+", f"{path} {text}")}
        self.uuids = {"-".join("0" * n for n in (8, 4, 4, 4, 12))} | set(re.findall(r"\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b", "\n".join(self.texts.values())))
        for t in self.things.values():
            self.nodes(t)
        self.called()

    def module(self, root: str, path: str, text: str) -> None:
        folder, name, *rest = path.split("/")
        keys = [f"file/{root or stands.SRC}/{path}"]
        if len(rest) == 2 and folder in FOLDERS:
            keys += ["common/" + name] if folder == "CommonModules" else [f"{MODULES[rest[1][:-4]]}/{FOLDERS[folder].en}/{name}"] if rest[1][:-4] in MODULES else []
        found = self.methods[root, path] = methods(text)
        self.owners[root, path] = keys[-1]
        lines, code = text.split("\n"), strip(text).split("\n")
        for key in keys:
            title = key.partition("/")[2] if key.startswith("file/") else ".".join([FOLDERS[folder].ru, name, *([] if folder == "CommonModules" else [TITLES[rest[1][:-4]]])])
            place = {"root_id": root, "path": path, "module": title}
            self.known("module/" + key, kind="module", name=title, **place)
            for i, x in enumerate(found):
                node, end = method(key, x["name"]), found[i + 1]["line"] if i + 1 < len(found) else len(lines)
                self.bodies[node] = ("\n".join(lines[x["line"] + 1:end]), "\n".join(code[x["line"] + 1:end]))
                self.known(node, kind="method", name=x["name"], is_export=x["export"], signature=x["head"], source=x["source"], at=x["at"], box=x["box"], **place)

    def known(self, node: str, **facts: Any) -> None:
        self.ids.add(node)
        self.facts.setdefault(node, []).append(facts)

    def flat(self, o: Any) -> Any:
        """Тот же ответ, но узлы расширения названы как в 0.4.10: method/common/…, а не method/ext/<расширение>/common/…. Если в этом расширении такого узла нет, имя остаётся как есть."""
        text = o if isinstance(o, str) else json.dumps(o, ensure_ascii=False)
        text = OWNED.sub(lambda x: x[1] + x[3] if x[2] in self.homes(x[1] + x[3]) else x[0], text)
        return text if isinstance(o, str) else json.loads(text)

    def homes(self, node: str) -> set[str]:
        """Где описан узел: имена расширений, а у самой конфигурации пустая строка."""
        return {f["root_id"].split("/")[-1] for f in self.facts.get(node, [])}

    def torn_names(self, text: str) -> list[str]:
        """Узел расширения назван в одном ответе и с расширением, и без него: для клиента это два разных узла."""
        old = {x[1] + x[3] for x in OWNED.finditer(text) if self.homes(x[1] + x[3]) == {x[2]}}
        return [f"узел {i} назван и с расширением, и без него" for i in sorted(old) if re.search(re.escape(i) + r"(?!\w)", text)]

    def link(self, kind: str, a: str, b: str, provenance: str = "resolved", sure: bool = True) -> None:
        self.links[kind, a, b] = (provenance, sure)

    def called(self) -> None:
        """Вызовы методов общих модулей и своего модуля. Необязательны вызов под одноимённым параметром и ПродолжитьВызов в перехватчике. Вызов через переменную сюда не попадает: его разбирает calls.ЧерезПеременную."""
        nodes = {i.casefold(): i for i in self.bodies}
        for key, found in self.methods.items():
            lines = strip(self.texts[key]).split("\n")
            for x in found:
                me = method(self.owners[key], x["name"])
                self.sites.setdefault(me, []).append((key, x["at"], "declaration", True))
                for hook in re.findall(r"""^&\w+\(["'](\w+)["']\)""", "\n".join(self.texts[key].split("\n")[x["box"][0]:x["line"]]), re.M):
                    if base_ := nodes.get(method(self.owners[key], hook).casefold()):
                        there = [[n, c.start(), n, c.end()] for n in range(x["line"], x["box"][2] + 1) for c in re.finditer(rf"(?i)(?<![\w.])(?:{PROCEED})(?=\s*\()", lines[n])]
                        self.hooks[me, base_] = len(there)
                        self.sites.setdefault(base_, []).extend((key, at, "call", False) for at in there)
                for n in range(x["line"], x["box"][2] + 1):
                    for c in re.finditer(r"(?<![\w.])(?:(\w+)\s*\.\s*)?(\w+)\s*\(", lines[n]):
                        to = nodes.get(method("common/" + c[1] if c[1] else self.owners[key], c[2]).casefold())
                        if to and [n, c.start(2)] != x["at"][:2]:
                            sure = str(c[1]).casefold() not in map(str.casefold, x["params"])  # параметр с именем модуля, см. calls.ОдноимённыйПараметр
                            self.sites.setdefault(to, []).append((key, [n, c.start(2), n, c.end(2)], "call", sure))
                            self.link("call", me, to, sure=sure)
        self.links = {(k, a, b): v for (k, a, b), v in self.links.items() if {a, b} <= self.ids}
        # Узлы, которые в графе есть наверняка. Остальных в нём нет, или они названы по файлу
        sure = {i for (_, *ends), (_, must) in self.links.items() if must for i in ends} | {i for key, own in self.owners.items() for i in ["module/" + own, *(method(own, x["name"]) for x in self.methods[key])]}
        self.sorts = {"/".join(i.split("/")[:2]) for i in self.ids} | {f"{p}/{k}" for p in ("module", "method") for k in (*MODULES.values(), "ext")}
        # shortcut: исключения для узлов, которых 0.4.10 не строит в графе (Report, Sequence, mdo/CommonModule, модули вне форм/команд/сервисов/ботов); сужать по мере расширения графа
        self.drawn = {i for i in sure if "1251" not in i and not re.match(r"\w+/(Report|Sequence)/|mdo/CommonModule/|(module|method)/(file/(?!.*/(Forms|Commands|Common(Forms|Commands)|\w+Services|Bots)/)|\w+/(DocumentJournal|SettingsStorage|FilterCriterion|Sequence)/)", i)}

    def xml(self, root: str, path: str, text: str) -> None:
        top = ElementTree.fromstring(text.encode("utf-8"))
        folder, _, rest = path.partition("/")
        if path == "Configuration.xml" or folder not in FOLDERS:
            return
        kind, name = FOLDERS[folder].en, rest.split("/")[0].removesuffix(".xml")
        if kind == "Subsystem":
            name = rest.removesuffix(".xml").replace("/Subsystems/", ".")
        t = self.things.setdefault((kind, name), Thing(kind, name))
        t.text += text
        self.main |= set() if root else {(kind, name)}
        if root:
            layer = self.layers.setdefault(root.split("/")[-1], {})
            layer[kind, name] = layer.get((kind, name), False) or "<ObjectBelonging>Adopted<" in text
        if path.endswith("Ext/Form.xml"):
            form = name if kind == "CommonForm" else rest.split("/")[2]
            self.forms.setdefault((kind, name), {})[form] = top
            self.main |= set() if root else {(kind, name, form)}
        elif path.endswith("Predefined.xml"):
            t.parts["Предопределённые элементы"] = {value(i, "Name"): None for i in top.iter() if tag(i) == "Item"}
            t.lists["Счета"] = [" ".join(value(i, p) for p in ("Name", "Code", "Description", "AccountType")) for i in top.iter() if tag(i) == "Item"]
        elif path.endswith("Content.xml"):
            t.lists["Состав плана обмена"] = [f"{value(i, 'Metadata')}: AutoRecord={value(i, 'AutoRecord')}" for i in kids(top, "Item")]
        elif path.endswith("Rights.xml"):
            t.lists["Права"] = [f"{value(o, 'name')}.{value(r, 'name')}={value(r, 'value')}" for o in kids(top, "object") for r in kids(o, "right")]
            for o in kids(top, "object"):
                self.link("role_reference", f"mdo/{kind}/{name}", "mdo/" + value(o, "name").replace(".", "/"))
        elif re.fullmatch(r"\w+/\w+\.xml", path) or kind == "Subsystem":
            self.object(t, top[0])

    def object(self, t: Thing, x: ElementTree.Element) -> None:
        t.uuid = x.get("uuid", "")
        t.synonyms |= {"": value(x, "Properties", "Synonym", "item", "content")}
        t.lengths = {n: f"Строка({value(x, 'Properties', p + 'Length')})" for n, p in (("Код", "Code"), ("Номер", "Number"), ("Наименование", "Description")) if value(x, "Properties", p + "Length") and value(x, "Properties", p + "Type") in ("", "String")}
        given = {"Владелец": kids(x, "Properties", "Owners", "Item"), "Период": value(x, "Properties", "InformationRegisterPeriodicity") not in ("", "Nonperiodical"),
                 **dict.fromkeys(("Регистратор", "НомерСтроки", "Активность"), value(x, "Properties", "WriteMode") == "RecorderSubordinate")}
        t.must = {("Реквизиты", n) for n in SURE.get(t.kind, set()) | {n for n, there in given.items() if there and n in STANDARD.get(t.kind, set())}}
        t.lists["Тип значения"] = type_of(kids(x, "Properties")[0]).split("; ")
        t.lists["Тип параметра"] = [type_of(kids(x, "Properties")[0], "CommandParameterType")]
        t.latest = set()
        for c in kids(x, "ChildObjects")[0:1] and list(kids(x, "ChildObjects")[0]):
            what, name = tag(c), value(c, "Properties", "Name")
            t.synonyms[f"{what}.{name}"] = value(c, "Properties", "Synonym", "item", "content")
            t.uuids |= {f"{what}.{name}": c.get("uuid", ""), **{f"{what}.{name}.{value(a, 'Properties', 'Name')}": a.get("uuid", "") for a in kids(c, "ChildObjects", "Attribute")}}
            t.latest |= {f"{what}.{name}", *(f"{what}.{name}.Attribute.{value(a, 'Properties', 'Name')}" for a in kids(c, "ChildObjects", "Attribute"))} if value(c, "Properties", "Name") else set()
            if what in PARTS:
                t.parts.setdefault(PARTS[what][0], {})[name] = type_of(kids(c, "Properties")[0])
                t.must.add((PARTS[what][0], name))
            elif what == "TabularSection":
                t.tabs[name] = {value(a, "Properties", "Name"): type_of(kids(a, "Properties")[0]) for a in kids(c, "ChildObjects", "Attribute")}
                t.must |= {(name, a) for a in t.tabs[name]}
                t.synonyms |= {f"{what}.{name}.Attribute.{value(a, 'Properties', 'Name')}": value(a, "Properties", "Synonym", "item", "content") for a in kids(c, "ChildObjects", "Attribute")}
            elif what == "ExtDimensionAccountingFlag":
                t.tabs.setdefault(STANDARD_TABS[t.kind][0], {})[name] = YES
            elif what == "Template":
                self.templates.setdefault((t.kind, t.name), []).append(c.text or "")
            elif what == "URLTemplate":
                t.rows[name] = [[value(a, "Properties", p) for p in ("Name", "HTTPMethod", "Handler")] for a in kids(c, "ChildObjects", "Method")]
            elif what == "Operation":
                t.rows.setdefault("Операции", []).append([name, value(c, "Properties", "ProcedureName"), ", ".join(value(a, "Properties", "Name") for a in kids(c, "ChildObjects", "Parameter"))])
            elif what == "IntegrationServiceChannel":
                t.rows.setdefault("Каналы", []).append([name, value(c, "Properties", "ReceiveMessageProcessing") or "—"])
        content = [i.text or "" for i in kids(x, "Properties", "Content", "Item") + kids(x, "Properties", "Content", "Object")]
        inner = [c.text or "" for c in kids(x, "ChildObjects", "Subsystem")]
        if t.kind in ("Subsystem", "FunctionalOption"):
            t.lists |= {"Состав": content, "Дочерние подсистемы": inner}
        if t.kind in STANDARD_TABS:
            tab, own = STANDARD_TABS[t.kind]
            t.must |= {(tab, n) for n in own - {"НомерСтроки"} | t.tabs.get(tab, {}).keys()}
        me = f"mdo/{t.kind}/{t.name.split('.')[-1]}"
        for n in [*content, *(f"Subsystem.{n}" for n in inner)] if t.kind == "Subsystem" else []:
            self.link("subsystem_membership", me, "mdo/" + n.replace(".", "/"), sure=n.split(".")[0] not in UNDRAWN)
        for i in kids(x, "Properties", "RegisterRecords", "Item"):
            self.link("register_records", me, "mdo/" + (i.text or "").replace(".", "/"), sure=t.kind == "Document")
        called = (value(x, "Properties", "Handler") or value(x, "Properties", "MethodName")).replace("CommonModule.", "method/common/").replace(".", "/")
        if t.kind == "EventSubscription":
            self.link("event_subscription", me, called, "string_resolved")
        elif t.kind == "ScheduledJob":
            self.hooks[me, called] = 1

    def nodes(self, t: Thing) -> None:
        at, me = f"{t.kind}/{t.name}", ""

        def add(parent: str, prefix: str, path: str, *names: str, sure: bool = True) -> str:
            node = f"{prefix}/{path}"
            self.known(node, kind=NODES.get(prefix, prefix), name=names[-1], qualified=".".join(names), location_unavailable="no_source_location")
            if parent:
                self.link("contains", parent, node, sure=sure)
            return node
        for n in dict.fromkeys((t.name, t.name.split(".")[-1])):
            me = add("", "mdo", f"{t.kind}/{n}", m.KINDS[t.kind].ru, n)
        if "." in t.name:  # путь к вложенной подсистеме пишут по-разному
            self.facts[me] = [{"kind": "mdo", "location_unavailable": "no_source_location"}]
        fields = {n for part in ("Реквизиты", "Измерения", "Ресурсы") for n in t.parts.get(part, {})}
        for n in fields | STANDARD.get(t.kind, set()):
            add(me, "attribute", f"{at}/{n}", t.full, n, sure=n in fields)
        own = STANDARD_TABS.get(t.kind, ("", set()))
        for tab, rows in {**({own[0]: {}} if own[0] else {}), **t.tabs}.items():
            box = add(me, "tabular_section", f"{at}/{tab}", t.full, "ТабличнаяЧасть", tab)
            for n in {*rows, *own[1]}:
                add(box, "ts_attr", f"{at}/{tab}/{n}", t.full, tab, n, sure=n in rows)
        for name, x in self.forms.get((t.kind, t.name), {}).items():
            common = t.kind == "CommonForm"
            key, title = (f"common/{name}", (m.KINDS[t.kind].ru, "Форма", name)) if common else (f"{at}/{name}", (t.full, "Форма", name))
            seen = t.kind in DRAWN and (t.kind, t.name, name) in self.main
            box, main = add("" if common else me, "form", key, *title, sure=seen), ""
            for n, (_, parent) in elements(x).items():
                add(f"form_item/{key}/{parent}" if parent else box, "form_item", f"{key}/{n}", *title, n, sure=seen)
            for c in kids(x, "Attributes", "Attribute"):
                node = add(box, "form_attr", f"{key}/{value_name(c)}", *title, "Реквизит", value_name(c), sure=seen)
                for ref in re.findall(r":(\w+?)(?:Ref|Object)\.(\w+)", " ".join(i.text or "" for i in kids(c, "Type", "Type"))):
                    self.link("data_binding", node, "mdo/" + "/".join(ref), sure=seen)
                    main = value_name(c) if ref == (t.kind, t.name) else main
            for i in x.iter():  # «Объект.Контрагент», «Объект.Товары.Номенклатура»
                head, *path = value(i, "DataPath").split(".")
                if i.get("name") and main and head == main and path:
                    what = "ts_attr" if len(path) > 1 else "tabular_section" if path[0] in t.tabs else "attribute"
                    self.link("data_binding", f"form_item/{key}/{value_name(i)}", "/".join((what, at, *path)), sure=seen and what != "tabular_section")

    def thing(self, kind: Any, name: Any) -> Thing | None:
        """Объект по виду на любом языке и имени в любом регистре."""
        en = next((k.en for k in m.KINDS.values() if str(kind).casefold() in (k.en.casefold(), k.ru.casefold(), k.many.casefold())), "")
        return next((t for (k, n), t in self.things.items() if k == en and n.casefold() == str(name).casefold()), None)

    def names(self, kind: str) -> list[str]:
        return [n for k, n in self.things if k == kind]

    def there(self, i: str) -> bool:
        """Есть ли такой узел. У вида узлов, которого сканер не знает (первое слово или первые два: module/form), сверяется, что имена в его пути взяты из проекта."""
        prefix, _, path = i.partition("/")
        sort, new = prefix, prefix not in PREFIXES
        if not new and re.fullmatch("[a-z_]+", kind := path.partition("/")[0]) and f"{prefix}/{kind}" not in self.sorts:
            sort, new, path = kind, True, path.partition("/")[2]
        words = re.findall(r"\w+", PART.sub("", path))
        return i in self.ids or bool(words) and (bare(i) in self.ids or new and sort != "unknown" and re.fullmatch("[a-z_]+", sort)) and set(words) <= self.words

    def key(self, where: dict) -> tuple[str, str]:
        return where.get("root_id") or "", where.get("path") or ""

    def span(self, where: dict, name: str = "range") -> list[int] | None:
        """Место как [строка, символ, строка, символ]. None, если его в ответе нет."""
        s, key = where.get(name), self.key(where)
        if not isinstance(s, dict):
            return None
        got = [s.get(k, 0) for k in ("start_line", "start_character", "end_line", "end_character")]
        # В файле с BOM 0.4.10 считает столбцы первой строки вместе с ним, об этом говорит layout.СBOM.столбцы. Такое место начинается с середины слова
        if key in self.bom and got[0] == 0 and re.fullmatch(r"\w\w", self.texts[key][max(got[1] - 1, 0):got[1] + 1]):
            got = [0, got[1] - 1, got[2], got[3] - (got[2] == 0)]
        return got

    def token(self, where: dict) -> str | None:
        """Текст, на который указывает место; None, если такого места в проекте нет."""
        key, at = self.key(where), self.span(where)
        lines = self.texts.get(key, "").split("\n")
        if key not in self.texts or not at or not 0 <= at[0] <= at[2] < len(lines):
            return None
        return lines[at[0]][at[1]:at[3] if at[0] == at[2] else None]

    def torn(self, where: dict) -> bool:
        """Край места попал в середину слова."""
        (a, b, c, d), lines = self.span(where) or [0] * 4, self.texts[self.key(where)].split("\n")
        return any(re.fullmatch(r"\w\w", lines[n][max(i - 1, 0):i + 1]) for n, i in ((a, b), (c, d)))

    def around(self, where: dict) -> list[int] | None:
        """Метод вокруг места."""
        at = self.span(where)
        return next((x["box"] for x in self.methods.get(self.key(where), []) if at and x["box"][:2] <= at[:2] and at[2:] <= x["box"][2:]), None)

    def calls(self, name: str) -> list[tuple[str, int, int]]:
        """Кто зовёт метод Модуль.Имя: (файл, мест в тексте, из них необязательных: под одноимённым параметром зовут не модуль, ПродолжитьВызов зовёт без имени)."""
        module, _, short = name.rpartition(".")
        out = []
        for (root, path), rows in self.methods.items():
            for x in rows:
                n = len(re.findall(rf"(?i)(?<!\w){re.escape(short)}\s*\(", self.bodies[method(f"file/{root or stands.SRC}/{path}", x["name"])][1]))
                more = self.hooks.get((method(self.owners[root, path], x["name"]), method("common/" + module, short)), 0)
                out += [(path, n + more, more + (n if module.casefold() in map(str.casefold, x["params"]) else 0))] if n + more else []
        return out

    def mentions(self, t: Thing | None) -> list[tuple[tuple[str, str], list[int], str, bool]]:
        """Где назван объект: в своём XML, в составе конфигурации и подсистем, в типах и в текстах запросов. Остальные места (права, журнал, параметр команды) 0.4.10 не показывает: они необязательны."""
        if not t:
            return []
        k, out = m.KINDS[t.kind], []
        for (root, path), text in self.texts.items():
            own = path == f"{k.folder}/{t.name}.xml"
            for i, x in enumerate(re.finditer(rf"<Name>()({t.name})</" if own else rf"<{k.en}>()({t.name})</" if path == "Configuration.xml" else rf"(?<!\w)({k.en}(?:Ref)?|{k.ru})\.({t.name})(?!\w)", text)):
                n, start = text.count("\n", 0, x.start(2)), text.rfind("\n", 0, x.start(2)) + 1
                sure = not i if own else bool(re.match(r"Configuration\.xml|Subsystems/|.*(\.bsl|/Template\.xml)$", path) or x[1].endswith("Ref") and re.fullmatch(r"(?!CommonCommands)\w+/\w+\.xml", path))
                out.append(((root, path), [n, x.start(2) - start, n, x.end(2) - start], "declaration" if own and not i else "read", sure))
        return out

    def linked(self, kind: str, a: str, b: str) -> int:
        """Сколько раз начало связи упоминает её конец: вызов в тексте метода, имя в XML объекта, ПродолжитьВызов в перехватчике."""
        if kind in SURE_LINKS or not re.fullmatch("[a-z_]+", str(kind)) or kind == "unknown":
            return int((kind, a, b) in self.links)
        if {(a, b), (b, a)} & self.hooks.keys() and (kind != "call" or a not in self.bodies):
            return int((a, b) in self.hooks and kind in HOOKED[a.split("/")[0]])
        name = re.escape(re.split("/|::", PART.sub("", b))[-1])
        if a in self.bodies:
            text, code = self.bodies[a]
            return len(re.findall(rf"(?i)(?<!\w){name}\s*\(", code)) + self.hooks.get((a, b), 0) if kind == "call" else len(re.findall(rf"(?i)(?<!\w){name}(?!\w)", text))
        return sum(len(re.findall(rf"(?<!\w){name}(?!\w)", t.text)) for (k, n), t in self.things.items() if a in (f"mdo/{k}/{n}", f"mdo/{k}/{n.split('.')[-1]}"))


def value_name(x: ElementTree.Element) -> str:
    return x.get("name", "")


def elements(x: ElementTree.Element) -> dict[str, tuple[str, str | None]]:
    """Элементы формы: имя → (вид, имя родителя)."""
    out: dict[str, tuple[str, str | None]] = {}

    def walk(node: ElementTree.Element, parent: str | None) -> None:
        for c in node:
            if tag(c) in ("Attributes", "Commands", "Events", "Columns"):
                continue
            if c.get("name") and c.get("id"):
                out[value_name(c)] = (tag(c), parent)
                walk(c, value_name(c))
            else:
                walk(c, parent)
    walk(x, None)
    return out


# ─────────────────────────── общие правила ───────────────────────────────────

def cut(x: Any) -> bool:
    """Сказано, что ответ урезан: флаги в корне/result/completeness или коды output_budget/result_cap в reasons."""
    if not isinstance(x, dict):
        return False
    if any(x.get(k) is True for k in ("truncated", "budget_exhausted")) or any(k.endswith("_budget_exhausted") and v is True for k, v in x.items()):
        return True
    for k, v in x.items():
        if k in ("result", "lookup", "freshness", "completeness") and cut(v):
            return True
        if "reasons" in k and isinstance(v, list) and any((e.get("code") if isinstance(e, dict) else e) in ("output_budget", "result_cap") for e in v):
            return True
    return False


def entire(a: Answer) -> bool:
    """Ответ не урезан: об этом не сказано ни полем, ни словами, и просили не малую его часть."""
    asked = a.args.get("max_output_tokens")
    return not cut(a.data) and not re.search(SHORTENED, a.text) and not (isinstance(asked, int) and asked < 5000)


def unasked(a: Answer, w: World) -> list[str]:
    """Пометка «урезан» прощает пропажу строк, поэтому у неё должна быть причина: предел просили, ответ велик или строк столько, сколько приходит по умолчанию."""
    r, size = {**a.data, **a.result}, len(a.full())
    short = cut(a.data) or r.get("dropped_count") or a.tool.startswith(("metadata", "query", "execute")) and re.search(SHORTENED, a.text)
    if not short or told(a).get("truncated") or size >= ROOMY or any(k.startswith(("limit", "top", "max_")) for k in a.args or {}):
        return []
    most = max((len(v) for k, v in r.items() if isinstance(v, list) and (a.tool != "symbol_info" or k == "candidates")), default=0)
    # Не поместилось ничего: справка о методе, который есть у сотен типов, и метод со строкой длиннее всего ответа
    long = a.tool == "search search_code" and any(a.args["query"].casefold() in f["source"].casefold() and max(map(len, f["source"].split("\n"))) > ROOMY for found in w.facts.values() for f in found if "source" in f)
    return say(most >= FIRST.get(a.tool, 10**9) or a.soft == "budget_exhausted" or long, f"сказано, что ответ урезан, а в нём {size} знаков и предела не просили")


def brief(x: Any) -> str:
    return (x if isinstance(x, str) else json.dumps(x, ensure_ascii=False))[:160]


def walk(w: World, x: Any, at: str = "", box: str = "") -> Iterable[str]:
    """Повторы, пустые поля, узлы и места, которых в проекте нет. box: имя списка или объекта, см. FILLED."""
    if isinstance(x, list):
        # объект узнаётся по id или адресу: остальное у второй строки о нём может быть другим
        for k, n in Counter(json.dumps(i.get("id") or i.get("address") or {q: v for q, v in i.items() if q not in ("rank", "score")} if isinstance(i, dict) else i, ensure_ascii=False, sort_keys=True) for i in x).items():
            if n > 1:
                yield f"{at}: повтор {k[:160]}"
        for i in x:
            if i in ("", None) and "roots" not in box:
                yield f"{at}: пустая строка"
            else:
                yield from walk(w, i, at + "[]", box)
    elif isinstance(x, dict):
        for k, v in x.items():
            if v in ("", None) and k in FILLED.get(box, ()):
                yield f"{at}.{k}: пусто в {brief(x)}"
            elif k in FILLED:
                yield from walk(w, v, f"{at}.{k}", k)
        if {"status", "reasons"} <= x.keys() and (x["status"] == "complete") == bool(x["reasons"]):
            yield f"{at}: {x['status']}, а причин {len(x['reasons'])}"
        if "error" not in x:  # в отказе назван узел, которого нет
            yield from node(w, x, at)


def named(name: str, i: str) -> bool:
    """Подходит ли имя узлу: «Цены.Курс» и method/common/Цены/Курс - да, «Чужой.Курс» - нет."""
    path = re.split("/|::", i)
    *owner, last = name.split(".")
    return last == path[-1].split(".")[-1] and all(path[1:2] == ["Subsystem"] or p in path or p in path[-1].split(".") or any(p == k.ru and k.en in path for k in m.KINDS.values()) or p in ("ОбщийМодуль", "ОбщаяФорма", "Форма", "Реквизит", "ТабличнаяЧасть") for p in owner)


def same(title: str, got: dict, want: dict) -> list[str]:
    """Известные поля одной строки. Поле, которого в ответе нет, замечает сравнение с прошлой версией."""
    bad = []
    for k, v in want.items():
        if isinstance(v, dict) and isinstance(got.get(k), dict):
            bad += same(f"{title}: {k}", got[k], v)
        elif None not in (v, got.get(k)) and got[k] != v:
            bad.append(f"{title}: {k} {brief(got[k])}, а в проекте {brief(v)}")
    return bad


ALIASES = {"periodicity": "InformationRegisterPeriodicity", "handler": "MethodName"}  # поля, которые в XML названы иначе


def russian(x: Any, w: World) -> Any:
    """Типы, виды и сигнатура при locale: en могут прийти по-английски. Слово, которого нет ни в проекте, ни в ENGLISH, не сверяется."""
    if isinstance(x, list):
        return [russian(i, w) for i in x]
    if isinstance(x, dict):
        return {k: russian(v, w) if k in ("members", "type", "return_type", "signature", "kind") else v for k, v in x.items()}
    said = re.sub(r"[A-Za-z]+", lambda i: ENGLISH.get(i[0], i[0]), x) if isinstance(x, str) else x
    return said if not isinstance(x, str) or said.islower() or set(re.findall("[A-Za-z]+", said)) <= w.words else None


def scalars(title: str, x: Any, text: str) -> list[str]:
    """Простые поля против XML: code_length - это <CodeLength>. Поле, которого в XML нет, не сверяется."""
    bad = []
    for k, v in x.items() if isinstance(x, dict) else ():
        own = [i.casefold() for i in re.findall(rf"(?i)<{ALIASES.get(k, k).replace('_', '')}>([^<]+)</", text)]
        bad += say(not isinstance(v, (int, str)) or not own or str(v).casefold() in own, f"{title}: {k} {v}, а в XML {', '.join(own[:3])}")
    return bad


def node(w: World, x: dict, at: str) -> Iterable[str]:
    where = x.get("location") if isinstance(x.get("location"), dict) else {}
    name = next((x[k] for k in ("name", "display", "symbol") if isinstance(x.get(k), str)), None)
    for k in ("id", "graph_id", "from", "to"):
        if isinstance(x.get(k), str):
            i = bare(x[k])
            if not w.there(x[k]):
                yield f"{at}.{k}: узла {i} в проекте нет"
            elif k in ("id", "graph_id") and name and not i.startswith("module/") and "location" not in at and at != "" and "findings" not in at and not named(PART.sub("", name), i):
                yield f"{at}: {name} и {i} - разные узлы"
    facts = w.facts.get(bare(str(x.get("id"))), [])
    if facts:
        got = {**x, "signature": str(x["signature"]).lstrip("\ufeff") if x.get("signature") else None, "path": where.get("path"), "root_id": where.get("root_id"), "at": w.span(where), "box": w.span(where, "enclosing_range")}
        if isinstance(x.get("source"), str):
            text = re.sub(r"\A(\s*(&|//).*\n)+", "", x["source"])  # над методом могут быть показаны комментарий и аннотации
            got["source"] = next((f["source"] for f in facts if cut(x) and f.get("source", "").startswith(text.rstrip())), text)
        yield from min((same(f"{at}: у {x['id']}", got, f) for f in facts), key=len)
    if isinstance(x.get("uuid"), str) and x["uuid"] not in w.uuids:
        yield f"{at}: uuid {x['uuid']} в проекте нет"
    for r in x.get("source_roots") or []:
        if not r.replace("\\", "/").endswith(("/" + stands.SRC, ROOT)):
            yield f"{at}.source_roots: лишний корень {r}"
    if isinstance(x.get("type_variants"), list) and isinstance(x.get("type"), str) and "; ".join(str(v.get("presentation")) for v in x["type_variants"]) != x["type"]:
        yield f"{at}: у {name} тип {x['type']}, а варианты {brief(x['type_variants'])}"
    for k in ("origin", "type_origin", "origins", "source_origins"):
        for o in x[k] if isinstance(x.get(k), list) else [x[k]] if isinstance(x.get(k), str) else []:
            label, mark, path = o.replace("\\", "/").partition(":")
            if (mark or k.endswith("origins")) and (label not in w.roots or not any(p == path or p.startswith(path + "/") for _, p in w.texts)):
                yield f"{at}.{k}: файла {o} в проекте нет"
    if where.get("path"):
        span, box, method_ = w.span(where), w.span(where, "enclosing_range"), w.around(where)
        if w.key(where) not in w.texts:
            yield f"{at}: файла {where.get('root_id')}:{where['path']} в проекте нет"
        elif span and w.token(where) is None:
            yield f"{at}: места {brief(where)} в файле нет"
        elif span and "findings" not in at and w.torn(where):
            yield f"{at}: место {span} начинается или кончается посреди слова"
        elif span and box and box != (method_ or box):
            yield f"{at}: место {span} внутри {method_}, а enclosing_range {box}"


def say(ok: Any, text: str) -> list[str]:
    return [] if ok else [text]


def _key(x: Any) -> tuple[type, str]:
    return (type(x), json.dumps(x, ensure_ascii=False, sort_keys=True) if isinstance(x, (dict, list)) else str(x))


def equal(title: str, got: Iterable, want: Iterable, whole: bool = True, also: Iterable = ()) -> list[str]:
    """Полное сравнение списков. whole=False: ответ урезан, недостающее не считается. also: строки, которые могут быть, а могут и не быть."""
    g, n = Counter(map(_key, got)), Counter(map(_key, want))
    extra, miss = g - n - Counter(map(_key, also)), n - g
    clash = {k[1] for k in extra} & {k[1] for k in miss}
    show = lambda k: f"{k[1]} ({k[0].__name__})" if k[1] in clash else k[1]  # noqa: E731
    return [f"{title}: лишнее «{show(k)}»" for k in extra] + ([f"{title}: нет «{show(k)}»" for k in miss] if whole else [])


def tables(text: str) -> list[tuple[str, int | None, list[list[str]], list[str]]]:
    """Разделы ответа: (заголовок, число в нём, строки таблицы, пункты списка)."""
    out: list[tuple[str, int | None, list[list[str]], list[str]]] = [("", None, [], [])]
    for line in re.sub(r"(?ms)^```.*?^```", "", text).split("\n"):
        if h := re.match(r"#{1,6} (.+?)(?: \((\d+)\))?$", line):
            out.append((h[1], int(h[2]) if h[2] else None, [], []))
        elif re.match(r"\W*(…|\.\.\.|(и )?ещё \d)", line):  # «| … ещё 25 |»: это не строка, а пометка
            continue
        elif line.startswith("|"):
            out[-1][2].append([c.strip() for c in line.strip().strip("|").split(" | ")])
        elif line.lstrip().startswith("- "):
            out[-1][3].append(line)
    return [(h, n, rows[2:] if len(rows) > 1 and set("".join(rows[1])) <= set("|-: ") else rows, items) for h, n, rows, items in out]


# ─────────────────────────── метаданные ──────────────────────────────────────

def tree(a: Answer, w: World) -> list[str]:
    spelled = lambda x: next((k for k in m.KINDS.values() if re.sub(r"\s", "", str(x)).casefold() in {n.casefold() for n in (k.ru, k.many, k.en, k.folder)}), None)  # noqa: E731
    kind, parts = spelled(a.args.get("filter")), tables(a.text)
    if a.args.get("filter") and not kind:  # поиск по части имени
        found, layer, k = [], "", None
        for line in a.text.split("\n"):  # заимствованный объект стоит и в разделе своего расширения
            if line.startswith("## "):
                layer = line
            elif line.startswith("# "):
                k = spelled(re.sub(r" \(\d+\)$", "", line[2:]))
            elif line.startswith("- ") and k:
                found.append((layer, k, line[2:].split(" ")[0].removeprefix(f"{k.ru}.").replace(".Subsystem.", ".")))
        return [f"{k.ru}: лишнее «{n}»" for _, k, n in found if n not in w.names(k.en)] + [f"повтор «{n}»" for (*_, n), c in Counter(found).items() if c > 1]
    if not kind and len(w.roots) > 1:  # виды названы отдельно по каждому корню
        return []
    if not kind:
        head, rows = re.search(r"(?m)^\w+ объектов: (\d+)", a.text), [r for _, _, rows, _ in parts for r in rows]
        whole = entire(a)
        want = {n: len(w.names(k.en)) for k in m.KINDS.values() for n in (k.ru, k.many)}
        same_ = a.data.get("categories")
        bad = equal("категории", [f"{k}: {n}" for k, n in same_.items()], [": ".join(r) for r in rows]) if isinstance(same_, dict) else []
        bad += [f"категория {' | '.join(r)}: в проекте {want.get(r[0], 0)}" for r in rows if len(r) < 2 or str(want.get(r[0])) != r[1]] + [f"повтор категории {k}" for k, n in Counter(r[0] for r in rows).items() if n > 1]
        return bad + say(not whole or head and int(head[1]) == sum(int(r[1]) for r in rows if r[1:] and r[1].isdigit()), f"в заголовке {head and head[1]}, а в строках другое число")
    # «- Имя», «- Имя [Сервер] [ObjectBelonging=Adopted]», «- Вид.Имя»; у вложенной подсистемы путь через Subsystem. Под строкой может быть строка свойств.
    # С расширениями у каждого слоя свой раздел и заимствованный объект стоит в двух. Ответ без разделов - только сама конфигурация
    own, all_ = [n for n in w.names(kind.en) if (kind.en, n) in w.main], entire(a)
    layers = {"": own, **{f"Расширение {root}": [n for k, n in rows if k == kind.en] for root, rows in w.layers.items()}}
    got: dict[str, list[str]] = {"": []}
    heads: dict[str, int] = {}
    marked: set[tuple[str, str]] = set()
    bad, layer, prior = [], "", ""
    for line in a.text.rstrip().split("\n"):
        row = re.fullmatch(r"- ([\w.]+)((?: (?:\[[^\]]*\]|\([^)]*\)))*)", line.replace("\\", ""))
        prop = re.fullmatch(r"  (ObjectBelonging=\w+); UUID=([\w-]+); ExtendedConfigurationObject=[\w-]+", line)
        if row:
            prior = row[1].replace(".Subsystem.", ".") if kind.en == "Subsystem" else row[1].removeprefix(kind.ru + ".")
            got[layer].append(prior)
        elif prop:
            t = w.thing(kind.en, prior)
            bad += say(not t or prop[2] == t.uuid or w.layers and prop[2] in w.uuids, f"{prior}: чужой UUID {prop[2]}")
        elif line.startswith("## ") and len(w.roots) > 1:
            layer = "" if line.startswith("## Базовая конфигурация ") else line[3:]
            bad += say(layer in layers and (layer or not got[""]) and (not layer or layer not in got), f"лишний раздел «{line}»")
            got.setdefault(layer, [])
        elif head := re.fullmatch(r"# (.+?) \((\d+)\)", line):
            bad += say(head[1].replace(" ", "").casefold() in (kind.ru.casefold(), kind.many.casefold()) and layer not in heads, f"лишний заголовок «{line}»")
            heads[layer] = int(head[2])
        elif line and not line.startswith("-- "):
            bad.append(f"строка не узнана: {line[:100]}")
            prior = ""  # пометка этой строки не относится к соседнему объекту
        if prior and (mark := re.search(r"ObjectBelonging=(\w+)", line)):
            want = "Adopted" if w.layers.get(layer.partition(" ")[2], {}).get((kind.en, prior)) else "Own"
            bad += say(mark[1] == want or mark[1] == "Unknown" and kind.en in UNMARKED, f"{layer or 'конфигурация'}: у {prior} {mark[1]}, а в выгрузке {want}")
            marked.add((layer, prior))
    for layer, names in got.items():
        bad += [f"{layer}: {n} заимствован, а в ответе как свой" for n in names if w.layers.get(layer.partition(" ")[2], {}).get((kind.en, n)) and (layer, n) not in marked]
        bad += say(layer not in heads or heads[layer] == len(names) or not all_ and heads[layer] > len(names), f"в заголовке {layer} {heads.get(layer)}, а строк {len(names)}")
        bad += equal(f"{kind.ru} {layer}".strip(), names, layers.get(layer, []), all_, set(w.names(kind.en)) - set(own) if len(got) == 1 else ())
    if isinstance(a.data.get("items"), list) and all_:
        bad += equal("items", [f"{x.get('scope')} {str(x.get('name')).replace('.Subsystem.', '.')}" for x in a.data["items"]], [f"{layer.partition(' ')[2] or 'base'} {n}" for layer, names in got.items() for n in names])
    return bad + ([f"нет раздела «{k}»" for k, names in layers.items() if names and k not in got] if all_ and len(got) > 1 else [])


def shown(t: Any) -> str | None:
    """Тип из structuredContent в той же записи, что и в тексте. None: такую запись сканер не знает."""
    for k, v in t.items() if isinstance(t, dict) else ():
        if k == "Ref":
            return f"{m.KINDS[v['mdo_type']].ru if v['mdo_type'] in m.KINDS else v['mdo_type']}.{v['name']}"
        if k in ("String", "Number", "Platform", "PlatformNamed"):
            return {"String": lambda: f"Строка({v['length']})" if v.get("length") else "Строка", "Number": lambda: f"Число({v['precision']}, {v['scale']})"}.get(k, lambda: {"ValueTable": "ТаблицаЗначений"}.get(v, v))()
    return {"Boolean": YES, "DateTime": "ДатаВремя"}.get(t, t) if isinstance(t, str) else None


def plain(x: ElementTree.Element) -> dict[str, Any]:
    """Узел XML так, как его передаёт программа."""
    space, _, name = x.tag[1:].rpartition("}")
    return {"attributes": {k: f"{{{space}}}{v}" if k.endswith("}type") and ":" not in v else v for k, v in x.attrib.items()}, "children": [plain(c) for c in x], "name": name, "namespace": space, "text": x.text if (x.text or "").strip() else None}


def usual(x: Any) -> Any:
    """Узел из ответа без полей, которых нет у plain(): новое поле - не ошибка."""
    if isinstance(x, list):
        return [usual(i) for i in x]
    return {k: usual(v) if k == "children" else v for k, v in x.items() if k in ("attributes", "children", "name", "namespace", "text")} if isinstance(x, dict) else x


def squeezed(a: Answer, box: dict, heads: dict[str, str]) -> list[str]:
    """Урезанная карточка: показано столько, сколько сказано, а в тексте те же имена, что в structuredContent."""
    bad = []
    for k, v in (a.data.get("omitted_counts") or {}).items():
        if isinstance(v, dict) and isinstance(box.get(k), list) and None not in (v.get("shown"), v.get("total")):
            bad += say(v["shown"] == len(box[k]) and v.get("remaining") in (None, v["total"] - v["shown"]), f"{k}: показано {len(box[k])}, а сказано {brief(v)}")
    for h, _, rows, items in tables(a.text):
        if isinstance(box.get(heads.get(h, "")), list) and items and not rows and all(re.fullmatch(r"- [\w.]+", i) for i in items):
            bad += equal(f"{h} в тексте", [i[2:] for i in items], [x.get("name") or x.get("event") or (x.get("path") or [""])[-1] if isinstance(x, dict) else x for x in box[heads[h]]])
    return bad


def card(a: Answer, w: World) -> list[str]:
    """Карточка: строки таблиц и списков ровно те, что в XML объекта, в тексте и в structuredContent."""
    t = w.thing(a.args.get("object_type"), a.args.get("object_name"))
    if not t:
        return []
    if "predefined_code" in a.args:
        o = a.data.get("object") or {}
        if not o:
            return []
        got = " ".join(str(o.get(k)) for k in ("name", "code", "description", "account_type"))
        want = [r for r in t.lists.get("Счета", []) if r.split()[1:2] == [str(a.args["predefined_code"])]]
        return equal("счёт", [got], want) + scalars("счёт", o, t.text) + same("счёт", a.data, {"chart": t.name})
    whole, bad = entire(a), []

    def compare(title: str, rows: list[tuple], own: dict[str, str | None], tab: str = "", part: str = "") -> list[str]:
        return ([f"{title}: лишнее «{n}: {x}»" for n, x in rows if not t.fits(n, x, own, tab)] + [f"{title}: повтор «{n}»" for n, k in Counter(n for n, _ in rows).items() if k > 1]
                + ([f"{title}: нет «{n}»" for p, n in sorted(t.must) if p == (part or tab or title) and n not in {r[0] for r in rows}] if whole else []))
    inner = re.findall(r"(?m)^### (.+?)(?: \(\d+\))?$", a.text)
    if whole and a.text.startswith("#"):
        bad += [f"нет раздела «{p}»" for p in sorted({p for p, _ in t.must} - {h for h, *_ in tables(a.text)})]
    for head, number, rows, items in tables(a.text)[1:]:
        if head == "Табличные части":
            bad += say(number == len(t.tabs) or not whole and number and number < len(t.tabs), f"табличных частей {number}, а их {len(t.tabs)}")
        elif head in t.tabs or head in t.parts and rows or head in ("Реквизиты", "Измерения", "Ресурсы"):
            named_ = [(r[0], r[1] if len(r) > 1 else "") for r in rows] or [(i[2:], None) for i in items]  # в малый бюджет показаны одни имена
            bad += compare(head, named_, t.tabs[head] if head in t.tabs else t.parts.get(head, {}), head if head in t.tabs else "")
        elif head in t.parts:
            bad += equal(head, [i[2:] for i in items if not i.startswith("- Разрешённый тип")], t.parts[head], whole)
        elif head in t.rows:
            bad += equal(head, [" | ".join(r) for r in rows], [" | ".join(r) for r in t.rows[head]], whole)
        elif head in HEADS or head in inner:
            bad += say(not rows and not (number and items), f"{head}: у {t.full} такого раздела нет")
        elif head != "URLTemplates":  # раздела, которого сканер не знает, он не проверяет
            continue
        size = len(rows) or len([i for i in items if not i.startswith("- Разрешённый тип")])
        bad += say(number in (None, size) or not whole and number > size or head == "Табличные части" or head == "URLTemplates" and number == len(t.rows), f"{head}: в заголовке {number}, а строк другое число")
    bad += equal("URLTemplate", re.findall(r"(?m)^- URLTemplate: (.*)$", a.text), re.findall(r"<Template>([^<]*)</Template>", t.text) if t.kind == "HTTPService" else [], whole)
    types = re.findall(r"(?m)^- (?:Разрешённый тип значения|Тип значения) характеристик: (.*)$", a.text)
    bad += say(len(types) in (0, 2) and all(x.split("; ") == t.lists.get("Тип значения") for x in types) or not whole, f"типы значений характеристик: {types}")
    seen = set()
    for line in a.text.split("\n"):  # свойства до первого раздела: «- Синоним Attribute.Склад [ru]: Склад», «Состав: […]»
        if line.startswith("## "):
            break
        if p := re.match(r"- (Синоним|\w+) (\w+\.[\w.]+)(?: \[\w+\])?: (.*)", line):
            bad += say(p[2] in t.synonyms and (p[1] != "Синоним" or p[3] == t.synonyms[p[2]]), f"лишнее свойство «{line[:100]}»")
        elif s := re.match(r"- Синоним объекта \[\w+\]: (.*)", line):
            bad += say(s[1] == t.synonyms.get(""), f"чужой синоним «{s[1]}»")
        elif c := re.match(r"(Состав|Дочерние подсистемы): (\[.*\])", line):
            bad += equal(c[1], json.loads(c[2]), t.lists.get(c[1], []), whole)
        elif c := re.match(r"Состав плана обмена \((\d+)\)", line):
            got = re.findall(r"(?m)^- ([\w.]+: AutoRecord=\w+)$", a.text)
            bad += equal("Состав плана обмена", got, t.lists["Состав плана обмена"], whole) + say(int(c[1]) == len(got) or not whole and int(c[1]) > len(got), f"в заголовке {c[1]} объектов плана обмена, а строк {len(got)}")
        elif c := re.match(r"Предопределённый счёт (\w+): ", line):
            bad += say(c[1] in t.parts.get("Предопределённые элементы", {}), f"лишний счёт {c[1]}")
        elif s := re.match(r"- (Реквизиты|Измерения|Ресурсы)\.(\w+): ", line):  # почему тип не показан
            bad += say(s[2] in t.parts.get(s[1], {}) or t.standard(s[2]), f"лишнее свойство «{line}»")
        elif s := re.match(r"\s*- (Источник|Событие|Обработчик|Модуль|Метод|RootURL|Namespace): (.*)", line):
            bad += say(s[2] in t.text or ("", s[2]) in w.texts and t.name in s[2], f"чужое свойство «{line.strip()}»")
        elif s := re.match(r"- (\w+): (.*)", line):  # у остальных свойств сверяется то, что есть в XML: новое свойство не ошибка
            own = re.search(rf"<{s[1]}>([^<]*)</{s[1]}>", t.text)
            bad += say(not own or s[2] in (own[1], "unknown"), f"чужое свойство «{line}»")
        elif line.startswith("- Синоним ") or line.startswith("-") and not re.match(r"- \w[^:]*: *\S", line):
            bad.append(f"строка не узнана: {line[:100]}")
        key = line if "Источник" in line else line.split(": ")[0]  # источников у подписки бывает несколько, остальное - по одному
        if line.lstrip().startswith(("- ", "Предопределённый счёт ")) and key in seen:
            bad.append(f"повтор «{line[:100]}»")
        seen.add(key)
    o = a.data.get("object") or {}
    title = {"ru": t.synonyms.get("")}
    own = {"object_belonging": None if "<ObjectBelonging>" in t.text else "Own", "name": t.name, "local_name": t.name.split(".")[-1], "mdo_type": t.kind, "kind": t.kind, "uuid": t.uuid, "synonym": title, "read_properties": {"synonym": title}}
    bad += same(t.full, a.data, {"name": t.name, "chart": t.name}) + same(t.full, {**o, **(o.get("identity") or {})}, own)
    bad += scalars(t.full, {k: v for k, v in o.items() if k not in ("name", "kind")}, t.text) + scalars(t.full, o.get("rights"), t.text) + scalars(t.full, o.get("read_properties"), t.text)
    bad += say(not isinstance(o.get("parameter_type"), dict) or shown(o["parameter_type"]) == t.lists["Тип параметра"][0], f"тип параметра {o.get('parameter_type')}")
    if t.kind == "Constant":  # 0.4.10 типа не показывает, об этом говорит card.constant.type
        told_ = [x for x in (shown(o.get("constant_type")), *re.findall(r"(?m)^(?:- )?Тип: (.*)$", a.text)) if x]
        bad += [f"тип константы {x}" for x in told_ if x != "; ".join(t.lists["Тип значения"])]
    lists = {"attributes": "Реквизиты", "dimensions": "Измерения", "resources": "Ресурсы"}
    for key, head in lists.items():
        if isinstance(o.get(key), list):
            bad += compare(key, [(r.get("name"), shown(r.get("attr_type", r.get("type")))) for r in o[key]], t.parts.get(head, {}), part=head)
    for what, r in [(f"{k}.{r.get('name')}", r) for k, key in (("Attribute", "attributes"), ("TabularSection", "tabular_sections"), ("EnumValue", "enum_values")) for r in o.get(key) or [] if isinstance(r, dict)]:
        bad += same(f"{t.full}.{r.get('name')}", r, {"uuid": t.uuids.get(what)}) + [w_ for x in r.get("attributes") or [] for w_ in same(f"{r.get('name')}.{x.get('name')}", x, {"uuid": t.uuids.get(f"{what}.{x.get('name')}")})]
    bad += squeezed(a, o, {head: key for key, head in lists.items()} | {"Табличные части": "tabular_sections", "Значения перечисления": "enum_values"})
    if whole and isinstance(o.get("tabular_sections"), list):
        bad += [f"нет табличной части {n}" for n in t.tabs if n in {p for p, _ in t.must} and n not in [r.get("name") for r in o["tabular_sections"]]]
    for r in o.get("tabular_sections") or []:
        bad += compare(r.get("name") or "", [(x.get("name"), shown(x.get("attr_type", x.get("type")))) for x in r.get("attributes") or []], t.tabs[r["name"]], r["name"]) if r.get("name") in t.tabs else [f"лишняя табличная часть {r.get('name')}"]
    for key, head in (("enum_values", "Значения перечисления"), ("predefined_items", "Предопределённые элементы")):
        if isinstance(o.get(key), list):
            bad += equal(key, [r.get("name") if isinstance(r, dict) else r for r in o[key]], t.parts.get(head, {}), whole)
    p = o.get("read_properties") or {}
    for r in p.get("members") or []:
        path = ".".join(r["path"])
        bad += say(path in t.synonyms and (r.get("synonym") or {}).get("ru", t.synonyms[path]) == t.synonyms[path], f"лишнее свойство {path}: {r.get('synonym')}")
    if whole and "members" in p:
        bad += [f"нет свойств {i}" for i in t.latest - {".".join(r["path"]) for r in p["members"]}]
    for got, key in ((o.get("content"), "Состав"), (o.get("child_subsystems"), "Дочерние подсистемы"), (p.get("exchange_plan_content") and [f"{r['metadata']}: AutoRecord={r['auto_record']}" for r in p["exchange_plan_content"]], "Состав плана обмена"),
                     *((x and [shown(i) for i in x["Composite"]["types"]], "Тип значения") for x in (p.get("characteristic_value_type"), o.get("resolved_characteristic_value_type")))):
        if isinstance(got, list):
            bad += equal(key, got, t.lists.get(key, []), whole)
    if isinstance(p.get("predefined_accounts"), list):
        bad += [i for r in p["predefined_accounts"] for i in scalars(f"счёт {r.get('name')}", r, t.text)]
        bad += equal("счета", [" ".join(str(r.get(k)) for k in ("name", "code", "description", "account_type")) for r in p["predefined_accounts"]], t.lists["Счета"], whole)
    if "Права" in t.lists and o.get("rights"):
        limits = [usual(r["restrictions"]) for x in o["rights"].get("objects") or [] for r in x.get("rights") or [] if r.get("restrictions")]
        bad += equal("ограничения", limits, [[plain(c) for c in kids(r, "restrictionByCondition")] for x in kids(ElementTree.fromstring(next(v for (_, f), v in w.texts.items() if f.endswith(f"{t.name}/Ext/Rights.xml"))), "object") for r in kids(x, "right") if kids(r, "restrictionByCondition")], whole)
        bad += equal("права", [f"{x.get('object')}.{r.get('name')}={str(r.get('value')).lower()}" for x in o["rights"].get("objects") or [] for r in x.get("rights") or []], t.lists["Права"], whole)
    return bad


def form(a: Answer, w: World) -> list[str]:
    t = w.thing(a.args.get("object_type"), a.args.get("object_name") or a.args.get("form_name"))
    o = a.data.get("object") or {}
    if not t or not o:
        return same("форма", a.data, {"name": a.args.get("form_name")})
    known, whole = w.forms.get((t.kind, t.name), {}), entire(a)
    if "items" in o:
        want = [f for f in known if a.args.get("root_id") or (t.kind, t.name, f) in w.main]  # про формы расширения есть своя проверка
        return equal("формы", [i.get("name") for i in o["items"]], want, whole, set(known) - set(want)) + equal("формы в тексте", re.findall(r"(?m)^- (\w*) \[", a.text), want, whole, set(known) - set(want))
    x, f = known.get(o.get("name")), o.get("form") or o
    if x is None:
        return [f"формы {o.get('name')} в эталоне нет"]
    want, ids = elements(x), {e.get("id"): e.get("name") for e in f.get("elements") or []}
    fields = {value_name(i): (str(int(i.get("id", "0")) % 2**32), value(i, "DataPath") or None) for i in x.iter() if i.get("name") and i.get("id") and tag(i) not in ("Attribute", "Command", "Column")}  # у командной панели id = -1
    bad = equal("элементы", [f"{e.get('name')}: {e.get('kind')} в {ids.get(e.get('parent_id'))}" for e in f.get("elements") or []], [f"{n}: {k} в {p}" for n, (k, p) in want.items()], whole)
    bad += [f"у элемента {e.get('name')} id {e.get('id')} и данные {e.get('data_path')}, а в форме {fields[e['name']]}" for e in f.get("elements") or [] if e.get("name") in fields and (str(e.get("id")), e.get("data_path")) != fields[e["name"]]]
    bad += [i for x_ in (a.data, o, o.get("identity") or {}) for i in same("форма", x_, {"name": a.args.get("form_name")})] + scalars("форма", o.get("identity"), "".join(v for (_, i), v in w.texts.items() if i.endswith(f"Forms/{o.get('name')}.xml")))
    cols = [f"{value_name(c)}.{value_name(k)}" for c in kids(x, "Attributes", "Attribute") for k in kids(c, "Columns", "Column")]
    bad += equal("реквизиты", [".".join(e.get("path") or []) for e in f.get("attributes") or []], [value_name(c) for c in kids(x, "Attributes", "Attribute")] + cols, whole)
    events = [(None, e) for e in kids(x, "Events", "Event")] + [(value_name(p), e) for p in x.iter() if p.get("id") and tag(p) != "Command" for e in kids(p, "Events", "Event")]
    rows = [f"{o_}.{e.get('name')} {e.get('callType')} → {e.text}" for o_, e in events] + [f"{value_name(c)}.Action {e.get('callType')} → {e.text}" for c in kids(x, "Commands", "Command") for e in kids(c, "Action")]
    second = {f"{value_name(c)}.Action {e.get('callType')} → {e.text}" for c in kids(x, "Commands", "Command") for e in kids(c, "Action")[1:]}  # 0.4.10 его теряет, об этом говорит ext.form_command
    bad += equal("привязки", [f"{b.get('owner')}.{b.get('event')} {b.get('call_type')} → {b.get('procedure')}" for b in f.get("bindings") or []], [r for r in rows if r not in second], whole, second)
    owners = {None: "form", **{value_name(c): "command" for c in kids(x, "Commands", "Command")}}
    bad += [f"у привязки {b.get('owner')}.{b.get('event')} owner_kind {b['owner_kind']}" for b in f.get("bindings") or [] if b.get("owner_kind") not in (None, owners.get(b.get("owner"), "element"))]
    types = {value_name(c): type_of(c) for c in kids(x, "Attributes", "Attribute")} | {f"{value_name(c)}.{value_name(k)}": type_of(k) for c in kids(x, "Attributes", "Attribute") for k in kids(c, "Columns", "Column")}
    for e in f.get("attributes") or []:
        got, of = shown(e.get("attr_type")), types.get(".".join(e.get("path") or []))
        bad += say(not got or not of or got == of, f"реквизит {e.get('path')}: {got}, а в форме {of}")
    if whole:  # строки текста: «- Имя: тип [источник]», «- form None.OnOpen → ПриОткрытии (Before)», «- Группа (UsualGroup)»
        said = {h: [re.match(r"\s*- ([\w.]*)", i)[1] for i in items] for h, _, _, items in tables(a.text)}
        bad += equal("реквизиты в тексте", said.get("Реквизиты формы", []), [".".join(e.get("path") or []) for e in f.get("attributes") or []])
        bad += equal("элементы в тексте", re.findall(r"(?m)^- (\w*) \((\w+), id=", a.text), [(e.get("name"), e.get("kind")) for e in f.get("elements") or []]) + equal("обработчики в тексте", re.findall(r"(\w+) → (\w*)", a.text), [(b.get("event"), b.get("procedure")) for b in f.get("bindings") or []])
    heads = {"Реквизиты формы": "attributes", "Элементы формы": "elements", "Привязки": "bindings"}
    sizes = {h: len(items) for h, _, _, items in tables(a.text)}
    return bad + squeezed(a, f, heads) + [f"{h}: в тексте {sizes.get(h)} строк, в structuredContent {len(f.get(k) or [])}" for h, k in heads.items() if whole and sizes.get(h, 0) != len(f.get(k) or [])]


def template(a: Answer, w: World) -> list[str]:
    t, o = w.thing(a.args.get("object_type"), a.args.get("object_name")), a.data.get("object") or {}
    if not t or not o:
        return same("макет", a.data, {"name": a.args.get("template_name")})
    if "items" in o:
        known = w.templates.get((t.kind, t.name), [])
        return equal("макеты", [i.get("name") for i in o["items"]], known) + equal("макеты в тексте", re.findall(r"(?m)^- (\w*) \[", a.text), known)
    c, x = (o.get("content") or {}).get("composition") or {}, ElementTree.fromstring(m.SCHEMA_XML.encode("utf-8"))
    if not c or cut(a.data):
        return same("макет", a.data, {"name": a.args.get("template_name")})
    sets = [{"name": d.get("name"), "data_source": d.get("data_source"), "query": d.get("query"), "kind": str(d.get("kind")).rpartition("}")[2], "fields": usual(d.get("fields"))} for d in c.get("data_sets") or []]
    kind = "{http://www.w3.org/2001/XMLSchema-instance}type"
    want = [{"name": value(d, "name"), "data_source": value(d, "dataSource"), "query": value(d, "query"), "kind": d.get(kind, "").split(":")[-1], "fields": [plain(f) for f in kids(d, "field")]} for d in kids(x, "dataSet")]
    bad = [i for x_ in (a.data, o, o.get("identity") or {}) for i in same("макет", x_, {"name": a.args.get("template_name")})] + equal("наборы данных", sets, want)
    bad += equal("параметры", usual(c.get("parameters") or []), map(plain, kids(x, "parameter")))
    return bad + equal("источники", usual(c.get("data_sources") or []), map(plain, kids(x, "dataSource")))


# ─────────────────────────── граф, ссылки, символы ───────────────────────────

def graph(a: Answer, w: World) -> list[str]:
    """Связи: оба конца известны, начало упоминает конец, числа сходятся со строками."""
    r = a.result
    nodes, edges = r.get("nodes"), r.get("edges")
    if not isinstance(nodes, list) or not isinstance(edges, list):
        return []
    root, bad = (r.get("root") or {}).get("id") or a.args.get("id"), []
    bad += say(str(root).casefold() == str(a.args.get("id")).casefold(), f"спросили про {a.args.get('id')}, а ответ про {root}")
    near = {root, *(n.get("id") for n in nodes)}
    whole = not cut(a.data) and not r.get("connectors_dropped") and not r.get("dropped_count")
    shown = set()
    for e in edges:
        f, t = e.get("from") or root, e.get("to") or root
        shown.add((e.get("kind"), f, t))
        n = w.linked(e.get("kind"), f, t)
        bad += say(n, f"связи {f} → {t} ({e.get('kind')}) в проекте нет")
        mark, sure = w.links.get((e.get("kind"), f, t), (None, False))
        bad += same(f"связь {f} → {t}", e, {"provenance": mark if sure or e.get("kind") != "call" else None})
        bad += say(e.get("provenance") in {None, *PROVENANCE} - ({"visibility_blocked", "unresolved"} if (f, t) in w.hooks else set()), f"связь {f} → {t}: неизвестный provenance {e.get('provenance')}")
        bad += say(r.get("connectors_dropped") or {f, t} <= near, f"конца связи {f} → {t} нет среди узлов")
        bad += say(not (a.tool.endswith("callers") and "from" not in e or a.tool.endswith("callees") and "to" not in e), f"связь {f} → {t} в другую сторону")
        if "call_sites_total" in e and f in w.bodies:
            bad += say(e["call_sites_total"] == n and len(e["call_sites"]) == (n if not e.get("call_sites_truncated") else len(e["call_sites"])), f"{f} → {t}: мест вызова {e['call_sites_total']}, в тексте {n}")
        homes = [((x["root_id"], x["path"]), x["box"]) for x in w.facts.get(f, []) if "box" in x]
        for s in e.get("call_sites") or []:
            bad += say(not homes or (w.key(s), w.around(s)) in homes, f"{f} → {t}: место вызова {brief(s)} в другом методе")
            name = re.escape(re.split("/|::", t)[-1]) + (f"|{PROCEED}" if (f, t) in w.hooks else "")
            bad += say(re.fullmatch(rf"(?i)([\w.]+\.)?({name})(\s*\(.*\))?", w.token(s) or "") and not w.torn(s) and w.span(s, "enclosing_range") in (None, w.around(s)), f"{f} → {t}: место вызова {brief(s)} указывает не туда")
    if whole and a.args.get("depth", 1) == 1:
        kinds, marks = a.args.get("edge_kinds"), a.args.get("provenance")
        way = {"graph callers": "in", "graph callees": "out"}.get(a.tool) or a.args.get("dir") or "in"
        bad += [f"нет связи {f} → {t} ({k})" for (k, f, t), (p, sure) in w.links.items() if sure and (k, f, t) not in shown and (f == root and way != "in" or t == root and way != "out")
                and (not kinds or k in kinds) and (not marks or p in marks)]
    ends = {x for e in edges for x in (e.get("from"), e.get("to"))}
    if not r.get("connectors_dropped"):
        bad += [f"узел {n.get('id')} без связи" for n in nodes if n.get("id") not in ends]
    total, dropped = r.get("total"), r.get("dropped_count") or 0
    if r.get("dropped"):
        bad += [f"отброшен узел {i}, которого нет" for i in r["dropped"] if PART.sub("", i) not in w.ids or i in near] + say(len(r["dropped"]) == dropped or cut(a.data) and len(r["dropped"]) < dropped, f"отброшено {dropped}, а названо {len(r['dropped'])}")
    bad += say(r.get("returned") == len(nodes) and total == len(nodes) + dropped, f"returned {r.get('returned')}, total {total}, отброшено {dropped}, а узлов {len(nodes)}")
    bad += say(not r.get("connectors_dropped") or dropped, "connectors_dropped, а отброшенных узлов нет")
    bad += say(dropped or "confidence" not in r or (r["confidence"] == "resolved_only") == all(e.get("provenance") == "resolved" for e in edges), f"confidence {r.get('confidence')}, а связи {dict(Counter(e.get('provenance') for e in edges))}")
    for key in ("by_kind", "by_provenance"):
        bad += say(dropped or key not in r or r[key] == Counter(e.get(key[3:]) for e in edges), f"{key}: {r.get(key)}, а связей {len(edges)}")
    side = {"in_total": {e.get("from") for e in edges} - {None, root}, "out_total": {e.get("to") for e in edges} - {None, root}}
    return bad + [f"{k}: {r[k]}, а узлов {len(v)}" for k, v in side.items() if k in r and not dropped and "depth" not in a.args and r[k] != len(v)]


def graph_node(a: Answer, w: World) -> list[str]:
    n = a.result.get("node") or {}
    if "methods" not in n or cut(a.data):
        return []
    own = [x for f in w.facts.get(n.get("id"), []) for x in w.methods[f["root_id"], f["path"]]]  # у модуля с доработкой методы обоих слоёв вместе
    return equal("методы модуля", [f"{x.get('name')}, экспорт {x.get('is_export')}" for x in n["methods"]], [f"{x['name']}, экспорт {x['export']}" for x in own])


def graph_source(a: Answer, w: World) -> list[str]:
    items = a.result.get("items") or []
    return equal("тексты", [i.get("id") for i in items], a.args["ids"], entire(a)) + [f"у {i.get('id')} нет ни текста, ни отказа" for i in items if not (i.get("source") or i.get("error") or cut(i))]


def overview(a: Answer, w: World) -> list[str]:
    r = a.result
    kinds = ("methods", "mdos", "attributes", "tabular_sections", "forms", "form_items", "form_attributes")
    want = {"modules": len(set(w.owners.values())), "methods": sum(map(len, w.methods.values())), "edges": sum((r.get("edge_provenance") or {}).values()), "nodes": sum(r.get(k, 0) for k in kinds)}
    if any(isinstance(v, int) and k not in (*want, *kinds, "client_to_server_edges") for k, v in r.items()):
        del want["nodes"]  # есть счётчик, которого сканер не знает: он тоже может входить в сумму
    fewer = {"modules", "methods"} if "unreadable_files" in a.full() else set()  # сказано, что часть модулей не прочитана
    # Показаны только узлы, на которые кто-то указывает. Из состава объекта так считаются не все, поэтому обязательны остальные связи
    top, shown = a.args.get("top"), [bare(str(x.get("id"))) for x in r.get("top_by_centrality") or []]
    must = {b for (kind, _, b), (_, sure) in w.links.items() if sure and kind != "contains"}
    bad = say(min(1 if top is None else top, len(must)) <= len(shown) <= (10**6 if top is None else top) or cut(r), f"узлов {len(shown)}, а просили {top}")
    bad += [f"нет узла {i}" for i in sorted(must - set(shown))] if top and len(shown) < top and not cut(r) and not fewer else []
    return bad + [f"{k}: {r[k]}, в проекте {v}" for k, v in want.items() if k in r and not (r[k] == v or k in fewer and r[k] < v)]


def status(a: Answer, w: World) -> list[str]:
    d, unread = a.data, len([1 for _, p in w.methods if "1251" in p])
    return say(d.get("files") in (None, len(w.methods), len(w.methods) - unread) and d.get("unread_files") in (None, 0, unread), f"файлов {d.get('files')}, не прочитано {d.get('unread_files')}, а модулей {len(w.methods)}")


def candidates(x: dict, query: str, w: World) -> list[str]:
    """Кандидаты по имени: каждый содержит искомое так, как написано в match."""
    bad, rows, q = [], x.get("candidates") or [], query.casefold()
    for c in rows:
        name, full = str(c.get("display")).casefold(), json.dumps([c.get("id"), c.get("address"), c.get("display")], ensure_ascii=False).casefold()
        kind, _, own = q.partition(".")
        near = bool(own) and any(re.search(re.escape(x) + r'[^/".]*' + re.escape(own).replace(r"\.", "[/.]"), full) for x in KINDS.get(kind, ()))
        asked = (q, own) if near else (q,)  # спросили «Вид.Имя», а имя в ответе без вида. Имя обязано стоять сразу за видом: у другого объекта может быть такой же реквизит
        fits = {"exact": name == q or name.split(".")[-1] == q.split(".")[-1] and (near if own and kind in KINDS else all(p in full for p in q.split("."))), "prefix": name.startswith(asked) or name.split(".")[-1].startswith(asked), "substring": any(x in name or x in full for x in asked), "name": q.split(".")[-1] in full}.get(c.get("match"), True)
        ad = c.get("address") or {}
        same = {str(v).split(".")[-1] for v in (ad.get("symbol"), (ad.get("syntax_help") or {}).get("name")) if v} <= {str(c.get("display")).split(".")[-1]} and ad.get("graph_id") in (None, c.get("id"))
        spot = ad.get("location") or {}
        homes = [((f["root_id"], f["path"]), f.get("at")) for f in w.facts.get(str(c.get("id")), []) if "path" in f]
        bad += say(not spot or not homes or any(w.key(spot) == key and w.span(spot) in (at, None) for key, at in homes), f"у кандидата {c.get('display')} чужое место {brief(spot)}")
        bad += say(fits, f"кандидат {c.get('display')} не подходит под «{query}» ({c.get('match')})") + say(same and ad, f"у кандидата {c.get('display')} чужой адрес {brief(ad)}")
        kind = CATEGORIES.get(str(c.get("id")).split("/")[0])
        bad += say(kind in (None, c.get("category")) and re.fullmatch("[a-z_]+", str(c.get("match"))), f"у кандидата {c.get('display')} чужой вид {c.get('category')} или match {c.get('match')}")
        bad += say(not x.get("providers") or c.get("provider") in [p.get("provider") for p in x["providers"]], f"кандидата {c.get('display')} дал неизвестный {c.get('provider')}")
    bad += say(x.get("total_exact") is not False or x.get("truncated"), "total_exact: false, а ответ не урезан") + say(x.get("query") in (None, query), f"спросили {query}, а искали {x.get('query')}")
    return bad + say(x.get("total") == len(rows) and not x.get("truncated") or x.get("truncated") and x.get("total", 0) > len(rows), f"total {x.get('total')}, truncated {x.get('truncated')}, а кандидатов {len(rows)}")


def resolve(a: Answer, w: World) -> list[str]:
    """Слово ищется во всём пути узла: каждый, у кого оно есть, обязан быть среди кандидатов."""
    x, q = a.result, a.args["query"].casefold()
    if a.soft and "candidates" not in x:
        return []
    rows = x.get("candidates") or []
    ids = {bare(str(c.get("id"))) for c in rows}
    strange = [(str(c.get("id")).split("/")[0], json.dumps(c, ensure_ascii=False), str(c.get("display"))) for c in rows if bare(str(c.get("id"))) not in w.drawn]

    def renamed(i: str) -> bool:
        """Модуль или метод, названный по файлу, могут назвать и иначе: тот же вид, тот же файл, а у метода и то же имя."""
        path, _, name = i.partition("::")
        return "/file/" in i and any(kind == i.split("/")[0] and "/".join(path.split("/")[-4:]) in said and name in ("", re.split("::|[./]", shown)[-1]) for kind, said, shown in strange)
    lost = [i for i in sorted(w.drawn - ids) if q in i.casefold() and not renamed(i)] if entire(a) else []
    return candidates(x, a.args["query"], w) + [f"нет кандидата {i}" for i in lost]


def references(a: Answer, w: World) -> list[str]:
    d = a.data
    if "references" not in d:
        return candidates(d["lookup"], a.args.get("symbol") or "", w) if isinstance(d.get("lookup"), dict) else []
    asked = {"symbol": d.get("symbol"), "area_path_prefix": (d.get("area") or {}).get("path_prefix"), "area_root_id": (d.get("area") or {}).get("root_id")}
    rows, files, name = d["references"], d.get("files") or [], re.split("/|::|\\.", (d.get("anchor") or {}).get("graph_id") or a.args.get("symbol") or "")[-1]
    bad, per, sites = same("запрос", asked, {k: a.args.get(k) for k in asked}), Counter(), w.sites.get((d.get("anchor") or {}).get("graph_id") or "", [])
    sites = sites or w.mentions(w.thing(*str(a.args.get("symbol")).split(".")) if str(a.args.get("symbol")).count(".") == 1 else None)
    if entire(a) and len(rows) < a.args.get("limit", 50) and not a.args.keys() & {"kinds", "include_declaration", "area_path_prefix", "area_root_id"}:
        found = [(w.key(r["location"]), w.span(r["location"])) for r in rows]
        bad += [f"нет вхождения {key[1]}:{at[0]} ({kind})" for key, at, kind, sure in sites if sure and (key, at) not in found]
    for r in rows:
        at = r["location"]
        token = w.token(at)
        per[at.get("root_id") or "", at["path"]] += 1
        bad += say(token is not None and token.casefold() == name.casefold() or (w.key(at), w.span(at)) in [x[:2] for x in sites], f"вхождение {at['path']}:{at['range']['start_line']} указывает на «{(token or 'нет такого места')[:60]}», а не на {name}")
        bad += [f"вхождение {at['path']}:{place[0]}: {r.get('kind')}, а это {kind}" for key, place, kind, _ in sites if (key, place) == (w.key(at), w.span(at)) and r.get("kind") != kind and {r.get("kind"), kind} & {"declaration", "call"}]
        if token and at["path"].endswith(".bsl") and r.get("kind") in ("call", "declaration"):
            line, start, _, end = w.span(at)
            code = strip(w.texts[w.key(at)]).split("\n")[line]
            decl = any(x["at"][:2] == [line, start] for x in w.methods[w.key(at)])
            bad += say(code[start:end] == token and decl == (r["kind"] == "declaration"), f"вхождение {at['path']}:{line}: это не {r['kind']}")
        if token and "snippet" in r:
            line, start = w.texts[w.key(at)].split("\n")[w.span(at)[0]], r.get("snippet_start_character") or 0
            bad += say(line[start:start + len(r["snippet"])] == r["snippet"] and token.casefold() in r["snippet"].casefold(), f"чужая строка исходника: {r['snippet'][:80]}")
    counted = Counter({(f["location"].get("root_id") or "", f["location"]["path"]): f.get("count") for f in files})
    part = d.get("histogram_truncated") or d.get("total_is_lower_bound")
    bad += say(part or sum(counted.values()) == d.get("total"), f"total {d.get('total')}, по файлам {sum(counted.values())}")
    bad += say(len(rows) != d.get("total") or part or counted == per, f"по файлам {dict(counted)}, а вхождений {dict(per)}")
    return bad + say(len(rows) == d.get("total") or len(rows) == a.args.get("limit") or not entire(a) or d.get("total_is_lower_bound") or len(rows) < d.get("total", 0) and len(rows) >= 50, f"total {d.get('total')}, а вхождений {len(rows)}")


def members(d: dict, w: World, t: Thing, whole: bool) -> list[str]:
    """Состав объекта, табличной части или общей формы. Методы платформы эталон не знает."""
    bad: list[str] = []
    rows, tail, labels = d.get("members") or [], str(d.get("symbol")).removeprefix(t.full).strip("."), {"Реквизиты": "Реквизит", "Измерения": "Измерение", "Ресурсы": "Ресурс"}
    tab = next((n for n in {*t.tabs, STANDARD_TABS.get(t.kind, ("",))[0]} if n and n == tail), "")
    x = w.forms.get(("CommonForm", t.name), {}).get(t.name) if t.kind == "CommonForm" else None
    code = {y["name"] for (_, p), found in w.methods.items() if p.startswith(f"{m.KINDS[t.kind].folder}/{t.name}/") for y in found}
    if x is not None:
        handlers = {e.text for e in x.iter() if tag(e) == "Event"}
        known = {"form_element": set(elements(x)), "form_attribute": {value_name(c) for c in kids(x, "Attributes", "Attribute")}, "handler": handlers, "method": code}
        must = {(k, n) for k, names in known.items() for n in names}
    else:
        known = {"tabular_section": set() if tab else set(t.tabs), "enum_value": set(t.parts.get("Значения перечисления", {})), "method": code, "form_element": set(), "form_attribute": set(), "handler": code}
        must = {("attribute", n) for p, n in t.must if (p == tab if tab else p in labels)} | ({("tabular_section", p) for p, _ in t.must if p in t.tabs} if not tab else set())
    for r in rows:
        kind, name, place = r.get("member_kind"), r.get("name"), f"в составе {d.get('symbol')}"
        bad += say(re.fullmatch("[a-z_]+", str(r.get("origin")), re.I), f"{place} неизвестный источник {r.get('origin')} у {name}")
        bad += say(re.fullmatch("[a-z_]+", str(kind)), f"{place} неизвестный вид {kind} у {name}")
        if r.get("origin") == "platform" or kind not in known and kind != "attribute":
            continue
        part = next((p for p in labels if name in t.parts.get(p, {})), "Реквизиты")
        ok = t.fits(name, r.get("type"), t.tabs.get(tab, {}) if tab else t.parts.get(part, {}), tab) and r.get("kind") in (labels[part], None) if kind == "attribute" and x is None else name in known.get(kind, ())
        bad += say(ok, f"{place} нет «{r.get('kind')} {name}: {r.get('type')}»")
    bad += [f"повтор «{k}» в составе" for k, n in Counter(f"{r.get('member_kind')} {r.get('name')}" for r in rows).items() if n > 1]
    want = "form" if x is not None else "tabular section" if tab else "attribute" if tail else "metadata object"
    if whole and want != "attribute" and (rows or t.kind != "Sequence"):  # о последовательностях 0.4.10 не знает, а ответ без состава тоже верный
        there = {(r.get("member_kind"), r.get("name")) for r in rows}
        bad += [f"в составе {d.get('symbol')} не хватает «{k} {n}»" for k, n in sorted(must - there)]
        words = {"табличн": "ТабличнаяЧасть", "реквизит": "Реквизит", "измерен": "Измерение", "ресурс": "Ресурс", "элемент": "form_element", "обработчик": "handler"}  # «— 9 реквизит(ов), 1 табличн. част(и)»
        for number, word in re.findall(r"(\d+) (табличн|реквизит|измерен|ресурс|элемент|обработчик)", str(d.get("signature")).partition(" — ")[2]):
            got = len([r for r in rows if words[word] in (r.get("member_kind"), str(r.get("kind")).split(" ")[0])])
            bad += say(int(number) == got, f"в signature {number} {word}…, а в составе {got}")
    own = t.tabs.get(tab, {}) if tab else {n: v for p in labels for n, v in t.parts.get(p, {}).items()}
    bad += say(want != "attribute" or t.fits(tail, d.get("return_type"), own), f"у {d.get('symbol')} тип {d.get('return_type')}") + say(want == "attribute" or str(d.get("signature") or t.full).startswith(t.full), f"чужая сигнатура {d.get('signature')}")
    return bad + say(d.get("kind") in (want, None), f"{d.get('symbol')}: kind {d.get('kind')}, а это {want}")


def symbol(a: Answer, w: World) -> list[str]:
    d = russian(a.data, w) if a.args.get("locale") == "en" else a.data
    bad = candidates(d, a.args.get("symbol") or "", w) if "candidates" in d else []
    box, asked = d.get("container") or {}, str(a.args.get("symbol") or "").casefold()
    bad += say(not box.get("name") or "." not in asked or str(box["name"]).casefold() in asked, f"спросили {a.args.get('symbol')}, а ответ про {box.get('name')}")
    bad += say(not asked or str(d.get("symbol")).casefold() in (asked, "none") or "candidates" in d, f"спросили {a.args.get('symbol')}, а ответ про {d.get('symbol')}")
    kind = str(box.get("kind")).partition(" (")[0]  # «РегистрСведений (Ресурс)»
    t = w.thing({"Форма": "CommonForm"}.get(kind, kind), box.get("name"))
    words = asked.split(".") + [""]
    bad += say(t or not box or not (w.thing(*words[:2]) or w.thing("CommonModule", words[0])), f"такого объекта в проекте нет: {box}")
    if t and t.kind == "Constant" and asked == t.full.casefold():
        bad += say(d.get("return_type") in (None, "; ".join(t.lists["Тип значения"])), f"тип константы {d.get('return_type')}")
    if t and t.kind != "CommonModule":
        bad += members(d, w, t, entire(a) and not a.args.keys() & {"include", "member_kind", "member_name"})
    facts, name = w.facts.get(str(d.get("graph_id")), []), str(d.get("symbol") or "").split(".")[-1]
    bad += say(bare(str(d.get("graph_id"))) in {"None", *w.ids} or str(d["graph_id"]).split("/")[-1].casefold() == name.casefold(), f"{name} и {d.get('graph_id')} - разные узлы")
    places = d.get("definitions") or []
    for r in places:
        token = w.token(r["location"]) if r["location"].get("range") else name
        bad += say(token and (token == name or token.endswith("_" + name)), f"определение {r['location']['path']} указывает на «{token}», а не на {name}")
        module = r["location"].get("module") or {}
        folder = next((k.folder for k in m.KINDS.values() if k.ru == module.get("kind")), "такого вида нет")
        bad += say(not module or str(r["location"]["path"]).startswith(f"{folder}/{module.get('name')}/"), f"у определения {r['location']['path']} чужой модуль {module}")
        bad += say(r.get("source_extension") in (None, str(r["location"].get("root_id")).split("/")[-1]), f"определение {r['location']['path']} из расширения {r.get('source_extension')}")
    bad += [f"определений в {k}: {n}" for k, n in Counter(brief([r["location"].get(q) for q in ("root_id", "path", "range")]) for r in places).items() if n > 1]
    bad += [f"неизвестная роль {r.get('role')}" for r in places if r.get("role") not in ("base", "before", "after", "instead", "change_and_validate")]
    if facts and entire(a) and "include" not in a.args:
        found = [(w.key(r["location"]), w.span(r["location"])) for r in places]
        bad += [f"нет определения в {f['path']}" for f in facts if ((f["root_id"], f["path"]), f["at"]) not in found]
    if facts:
        bad += min((about(d, w, f) for f in facts), key=len)
    u = d.get("usages") or {}
    top = u.get("top_modules") or []
    kinds, used = {k.ru: k.folder for k in m.KINDS.values()}, w.calls(str(d.get("symbol")))
    whole, own, events = sum(n for _, n, _ in used), sum(o for _, _, o in used), len([1 for k, _, b in w.links if k == "event_subscription" and b == d.get("graph_id")])
    jobs = [i.split("/")[-1] for i, to in w.hooks if to == d.get("graph_id") and i.startswith("mdo/")]
    for r in top:
        kind, _, rest = str(r.get("module")).partition(".")
        if rest in jobs and kinds.get(kind) == "ScheduledJobs":
            continue
        there = [(n, o) for p, n, o in used if p.startswith(f"{kinds.get(kind)}/{rest.split('.')[0]}/")]
        bad += say(there and r.get("count") in (len(there), len([1 for n, o in there if n > o])), f"в usages модуль {r.get('module')}: {r.get('count')}, а методов с вызовом там {len(there)}")
    count = u.get("count", whole + events)
    return bad + say(whole - own + events <= count <= whole + events + len(jobs) and (not u or (count > events if top else whole == own and count <= events + len(jobs))), f"usages.count {u.get('count')}, а мест вызова {whole}, подписок {events}, заданий {len(jobs)}")


def about(d: dict, w: World, f: dict) -> list[str]:
    """Метод: сигнатура (ключевые слова в ней русские, у вызова по месту в файле нет параметров), первая строка и комментарий над ним."""
    said, own = d.get("signature") or f["signature"], f["signature"]
    for en, ru in (("Procedure", "Процедура"), ("Function", "Функция"), ("Export", "Экспорт"), ("Val ", "Знач "), ("Async ", ""), ("Асинх ", ""), (" ", "")):
        said, own = said.replace(en, ru), own.replace(en, ru)
    short, kind = own.partition("(")[0] + "()" if d.get("kind") == "method" else own, "procedure" if own.startswith("Процедура") else "function"
    bad = say(d.get("kind") in (kind, "method", None), f"{d.get('symbol')}: kind {d.get('kind')}, а это {kind}") + say(said in (own, short) and str(d.get("symbol")).split(".")[-1] == f["name"], f"{d.get('symbol')}: сигнатура {d.get('signature')}, а в модуле {f['signature']}")
    text, at = w.texts[f["root_id"], f["path"]].split("\n"), d.get("definition") or {}
    where = {"line": f["box"][0] + 1, "snippet": text[f["box"][0]]}
    bad += same(f"definition у {f['name']}", {**at, "snippet": str(at.get("snippet", where["snippet"])).lstrip("\ufeff")}, where) if at else []
    bad += say(not at or str(at.get("path")).replace("\\", "/").endswith("/".join((f["root_id"] or stands.SRC, f["path"]))), f"definition у {f['name']} из файла {at.get('path')}")
    notes = " ".join(line.lstrip("/ \t") for line in text if line.lstrip().startswith("//"))
    return bad + say(" ".join(str(d.get("doc") or "").split()) in " ".join(notes.split()), f"у {f['name']} чужое описание {d.get('doc')}")


def directives(w: World, key: tuple[str, str], line: int) -> list[str]:
    """Директивы и аннотации над объявлением в той записи, в какой их отдаёт карта файла."""
    out, lines = [], w.texts[key].split("\n")
    while line and lines[line - 1].startswith("&"):
        line -= 1
        out.insert(0, DIRECTIVES.get(re.match(r"&(\w+)", lines[line])[1], lines[line]))
    return out


def outline(a: Answer, w: World) -> list[str]:
    """Карта файла: методы и области на своих местах, у каждой строки известно, в какой она области."""
    d = a.data
    where = d.get("location") or {}
    if w.key(where) not in w.methods:
        return []
    code = w.methods[w.key(where)]
    zones = [z for z in areas(w.texts[w.key(where)])]
    inner = {"/" + z["name"] for z in zones if any(x["box"][0] < z["at"][0] < x["box"][2] for x in code)}  # область внутри метода могут показать, а могут и нет
    want = {"/" + z["name"]: {"kind": "region", "range": z["at"], "enclosing_range": z["box"]} for z in zones}
    for x in code if "members" in d else []:  # mode=regions показывает только области
        home = [z["name"] for z in zones if z["box"][0] < x["line"] < z["box"][2]]
        values = [{"name": n, "by_value": v, "default": {"state": "value", "text": t} if t else {"state": "required"}} for n, (v, t) in zip(x["params"], x["values"])]
        want[f"/{home[-1]}.{x['name']}" if home else "." + x["name"]] = {"kind": x["kind"], "range": x["at"], "enclosing_range": x["box"], "export": x["export"], "params": values, "directives": directives(w, w.key(where), x["line"])}
    got: list[tuple[str, dict]] = []

    def gather(box: dict, at: str) -> None:
        got.extend((f"{at}.{r.get('name')}", r) for r in box.get("members") or [])
        for r in box.get("regions") or []:
            got.append((f"{at}/{r.get('name')}", r))
            gather(r, got[-1][0])
    gather(d, "")
    bad = [f"лишнее {k}" for k, r in got if k not in want and (r.get("kind") in ("region", "procedure", "function") or r.get("name") not in w.words)] + [f"повтор {k}" for k, n in Counter(k for k, _ in got).items() if n > 1]
    for k, r in got:
        known = want.get(k, {})
        bad += same(k, {**r, "params": None, **{q: w.span({**where, **r}, q) for q in ("range", "enclosing_range")}}, known)
        if isinstance(r.get("params"), list) and "params" in known:
            bad += equal(f"параметры {k}", [p.get("name") for p in r["params"]], [p["name"] for p in known["params"]]) + [x for p, q in zip(r["params"], known["params"]) for x in same(f"{k}({q['name']})", p, q)]
    return bad + ([f"нет {k}" for k in want.keys() - inner - {k for k, _ in got}] if entire(a) else [])


# ─────────────────────────── поиск и справка ─────────────────────────────────

def ranked(a: Answer, rows: list[dict]) -> list[str]:
    d = a.data
    return (say(d.get("shown") == len(rows) and (d.get("total") == len(rows) or cut(d) and d.get("total", 0) > len(rows)), f"total {d.get('total')}, shown {d.get('shown')}, а строк {len(rows)}")
            + say([r["rank"] for r in rows if "rank" in r] in ([], list(range(1, len(rows) + 1))), "номера находок идут не подряд"))


def excerpt(line: str, own: str) -> bool:
    """Строка модуля целиком или, если она длинная, её часть с отметкой о пропуске."""
    line, own = line.strip(), own.strip()
    parts = [p.strip() for p in re.split(r"…|\.\.\.$", line)]
    return line == own or len(own) > max(len(line), 80) and len(parts) > 1 and any(parts) and bool(re.search(".*".join(map(re.escape, parts)), own))


def search(a: Answer, w: World) -> list[str]:
    hits, q = a.data.get("hits") or [], a.args["query"]
    bad, limit = ranked(a, hits), a.args.get("limit", 10)
    if re.fullmatch(r"\w+", q):  # слово целиком есть в этих методах, находка по каждому обязана быть
        want = [(key, x["name"]) for key, own in w.methods.items() if "1251" not in key[1] for x in own if re.search(rf"(?i)(?<!\w){q}(?!\w)", "\n".join(w.texts[key].split("\n")[x["box"][0]:x["box"][2] + 1]))]
        found = {((h.get("root_id") or "", h.get("path")), PART.sub("", str(h.get("symbol")))) for h in hits}
        bad += say(a.data.get("total", 0) >= min(limit, len(want)), f"total {a.data.get('total')}, а методов со словом «{q}» {len(want)}")
        bad += [f"нет находки {name} в {path}" for (root, path), name in want if ((root, path), name) not in found] if len(hits) == a.data.get("total") < limit else []
    for h in hits:
        key, name = (h.get("root_id") or "", h.get("path")), PART.sub("", str(h.get("symbol")))
        found = next((x for x in w.methods.get(key, []) if x["name"] == name), None)
        text = "\n".join(w.texts.get(key, "").split("\n")[h.get("line_start", 1) - 1:h.get("line_end", 0)]).casefold()
        part = PART.search(str(h.get("symbol"))) or found and found["line"] < h.get("line_start", 0) - 1 < next((x["line"] for x in w.methods[key] if x["line"] > found["line"]), 10**9)  # кусок длинного метода
        bad += say(found and found["kind"] == h.get("kind") and (part or h.get("line_start", 0) - 1 <= found["line"] < h.get("line_end", 0)), f"в {h.get('path')} нет «{h.get('kind')} {name}» в строках {h.get('line_start')}-{h.get('line_end')}")
        bad += say(any(p in text for p in re.split(r"[\s.]+", a.args["query"].casefold())) or part, f"в {name} нет слова «{a.args['query']}»")
        where = h.get("location") or {}
        spot = w.span(where, "enclosing_range")
        bad += say(not spot or spot == [h.get("line_start", 0) - 1, 0, h.get("line_end"), 0], f"у {name} строки {h.get('line_start')}-{h.get('line_end')}, а enclosing_range {spot}")
        bad += say(key == (where.get("root_id") or "", where.get("path")), f"у {name} два разных пути")
        size = h.get("line_end", 0) - h.get("line_start", 0) + 1
        lines_ = w.texts.get(key, "").split("\n")[max(h.get("line_start", 1) - 1, 0):]
        shown = (h.get("snippet") or "").split("\n")
        bad += say(len(lines_) >= len(shown) and all(map(excerpt, shown, lines_)), f"у {name} чужой текст")
        bad += say(len((h.get("snippet") or "").split("\n")) + (h.get("snippet_truncated_lines") or 0) == size, f"у {name} показано не столько строк, сколько в {h.get('line_start')}-{h.get('line_end')}")
    lines = re.findall(r"(?m)^#\d+ \[\S+\] (?:\[[^\]]*\] )?(\S+?):(\d+)-\d+ :: (.*) \(\w+\)$", a.text)
    return bad + (equal("находки в тексте", [f"{p.split(':')[-1]} {n} {s}" for p, n, s in lines], [f"{h.get('path')} {h.get('line_start')} {h.get('symbol')}" for h in hits]) if a.text.lstrip()[:1] != "{" else [])


def platform(a: Answer, w: World) -> list[str]:
    """Справка платформы: её состава эталон не знает. Имя строки обязано подходить под запрос и к своему reference_id."""
    d, listing = a.data, "items" in a.data
    rows, q = d.get("items" if listing else "hits") or [], str(a.args.get("name" if listing else "query") or "").casefold()
    from urllib.parse import unquote
    bad = ranked(a, rows)
    for r in rows:
        kind, _, rest = str(r.get("reference_id")).partition(":")
        owner, _, name = html.unescape(unquote(rest.rpartition("~")[0])).rpartition(":")
        bad += say(kind == r.get("kind") and name == html.unescape(str(r.get("name"))) and (owner == html.unescape(r.get("owner") or "") or not listing), f"{r.get('kind')} {r.get('owner')}.{r.get('name')}: чужой reference_id {kind}:{owner}:{name}")
        bad += say(q in f"{r.get('name')} {r.get('english_name')} {r.get('owner')} {r.get('snippet') or ''}".casefold(), f"{r.get('name')} не подходит под «{q}»") + say(not a.args.get("kind") or r.get("kind") == a.args["kind"], f"{r.get('name')}: вид {r.get('kind')}")
    lines = re.findall(r"(?m)^(\w+): (.+) \[(.+)\]$", a.text) if listing else re.findall(r"(?m)^#\d+ \[[\d.]+\] (.*) \((\w+)\)$", a.text)
    want = [(r.get("kind"), f"{r['owner']}.{r.get('name')}" if r.get("owner") else r.get("name"), r.get("reference_id")) for r in rows] if listing else [r.get("kind") for r in rows]
    return bad + (equal("строки в тексте", lines if listing else [k for _, k in lines], want) if a.text.lstrip()[:1] != "{" else [])


def syntax(a: Answer, w: World) -> list[str]:
    d, bad = a.data, []
    clear = lambda x: html.unescape(str(x))  # noqa: E731 - в именах справки 0.4.10 оставляет &lt; и &gt;
    for head, number, rows, items in tables(a.text):
        bad += say(cut(d) or "усеч" in a.text or number in (None, len(rows) or number) and (number is None or rows or items or "Констр" in head), f"{head}: в заголовке {number}, а строк {len(rows)}") + [f"{head}: повтор «{k}»" for k, n in Counter(r[0] for r in rows).items() if n > 1] + say(all(r[0] for r in rows), f"{head}: пустое имя")
        key = {"Методы": "methods", "Свойства": "properties", "Конструкторы": "constructors"}.get(head)
        if key == "constructors":
            bad += say(cut(d) or number == len(d.get(key) or []), f"{head}: в заголовке {number}, в structuredContent {len(d.get(key) or [])}")
        elif key and not cut(d):
            bad += equal(head, [clear(r[0]) for r in rows], [clear(r.get("name")) for r in d.get(key) or []])
    bad += [f"чужой конструктор {c.get('owner_type')}" for c in d.get("constructors") or [] if clear(c.get("owner_type")) != clear(d.get("english_name"))]
    for f in [f for v in d.values() for f in (v if isinstance(v, list) else [v]) if isinstance(f, dict) and isinstance((f.get("documentation") or {}).get("syntax"), str)]:
        bad += [f"у {f.get('name')} лишний параметр {p.get('name')}" for p in f.get("parameters") or [] if clear(p.get("name")) not in clear(f["documentation"]["syntax"])]
    if d.get("matches"):
        asked = a.args.get("name", "").rpartition(".")[2].casefold()  # «Массив.Добавить»
        bad += [f"чужой метод {r.get('name')}" for r in d["matches"] if asked not in (str(r.get("name")).casefold(), str(r.get("english_name")).casefold())] + [f"повтор типа {k}" for k, n in Counter(r.get("owner_type") for r in d["matches"]).items() if n > 1]
    return bad


# ─────────────────────────── диагностики и запросы ───────────────────────────

def findings(a: Answer, w: World, rules: set[str]) -> list[str]:
    r = a.result
    rows = r.get("findings")
    if not isinstance(rows, list):
        return []
    bad, counts = [], Counter(f.get("severity") for f in rows)
    only, text = set(a.args.get("codes") or []), (a.args.get("code") or "").split("\n")
    omitted = r.get("module_structure_omitted_codes") or []
    bad += say(set(omitted) <= (rules or set(omitted)) and r.get("module_structure_omitted", 0) >= len(omitted) and bool(r.get("module_structure_omitted")) == bool(omitted), f"module_structure_omitted {r.get('module_structure_omitted')}: {omitted}")
    for f in rows:
        at = f.get("location") or {}
        bad += say(set(f.get("tags") or []) <= {"Unnecessary", "Deprecated"}, f"у {f.get('code')} неизвестные метки {f.get('tags')}")
        bad += say(not rules or f.get("code") in rules, f"правила {f.get('code')} нет") + say(not only or f.get("code") in only, f"правило {f.get('code')} не просили")
        if at.get("range"):
            pair = [at["range"].get(k) for k in ("start_line", "start_character", "end_line", "end_character")], [f["range"].get(k) for k in ("start_line", "start_column", "end_line", "end_column")]
            bad += say(pair[0] == pair[1], f"у {f.get('code')} два разных места {pair}")
        bad += [f"у {f.get('code')} чужая ссылка на стандарт {s}" for s in f.get("standards") or [] if f"/{s.get('id')}/" not in s.get("url", "")]
        if at:
            bad += say(at.get("path") == a.args.get("path", "").removeprefix(stands.SRC + "/") and ("root_id" not in a.args or (at.get("root_id") or "") in (a.args["root_id"], "")), f"находка {f.get('code')} из чужого файла {at.get('path')}")
            own = [x["box"] for x in w.methods.get(w.key(at), []) if f.get("graph_id") and re.split("/|::", f["graph_id"])[-1] == x["name"]] if str(f.get("graph_id")).startswith("method/") else []
            bad += say(not own or w.around(at) in own, f"находка {f.get('code')} не внутри {f.get('graph_id')}: {w.span(at)}")
            bad += say(not (w.span(at) or [0])[0] or w.token(at) is None or not w.torn(at), f"место находки {f.get('code')} {w.span(at)} посреди слова")
        elif "code" in a.args and not r.get("context", {}).get("wrapper"):
            bad += say(0 <= f["range"]["start_line"] <= len(text), f"находка {f.get('code')} за концом кода: строка {f['range']['start_line']}")
    low = {"error": 0, "warning": 1, "info": 2, "hint": 3}  # счётчики называют и то, что скрыто по min_severity
    said = {k: v for k, v in (r.get("counts") or {}).items() if v and low.get(k, 0) <= low.get(a.args.get("min_severity") or "warning", 3)}
    return bad + say(said == counts or cut(a.data) and all(said.get(k, 0) >= v for k, v in counts.items()), f"counts {said}, а находок {dict(counts)}")


def aggregates(a: Answer, w: World, rules: set[str]) -> list[str]:
    r = a.result
    rows = r.get("aggregates") or []
    return ([f"правила {x.get('code')} нет" for x in rows if rules and x.get("code") not in rules] + [f"повтор правила {k}" for k, n in Counter(x.get("code") for x in rows).items() if n > 1] + [f"{x.get('code')}: файлов {x.get('files_affected')}, находок {x.get('count')}" for x in rows
            if not 0 < x.get("files_affected", 0) <= min(x.get("count", 0), r.get("files_total", 0))] + say(r.get("files_total") == len(w.methods), f"files_total {r.get('files_total')}, модулей {len(w.methods)}"))


def catalog(a: Answer, w: World, rules: set[str]) -> list[str]:
    rows, asked = a.data.get("entries") or [], a.args.get("codes")
    codes = [x.get("code") for x in rows]
    bad = [f"правила {c} нет" for c in codes if rules and c not in rules] + [f"повтор правила {c}" for c, n in Counter(codes).items() if n > 1]
    bad += say(a.data.get("count") == len(rows), f"count {a.data.get('count')}, а правил {len(rows)}")
    bad += say(a.data.get("total") in (None, len(rules or rows)) or not rules, f"total {a.data.get('total')}, а правил {len(rules)}")
    return bad + (equal("правила", codes + (a.data.get("unknown_codes") or []), asked) if asked else [])


def validate(a: Answer, w: World, rules: set[str]) -> list[str]:
    rows, lines = a.data.get("results") or [], a.args["query"].split("\n")
    bad = [f"повтор проверки {k}" for k, n in Counter(r.get("backend") for r in rows).items() if n > 1] + [f"неизвестная проверка {r.get('backend')}" for r in rows if r.get("backend") not in ("workspace_semantics", "platform")]
    bad += equal("корни", a.data["context"]["roots"], w.roots) if "context" in a.data else []
    found = [d for r in rows for d in r.get("diagnostics") or []]
    bad += [f"правила {d.get('code')} нет" for d in found if rules and d.get("code") not in rules]
    for d in found:
        (n, start), (last, end) = [(d.get(f"{k}_line", -1), d.get(f"{k}_column", -1)) for k in ("start", "end")]
        fits = 0 <= n <= last < len(lines) and 0 <= start <= len(lines[n]) and 0 <= end <= len(lines[last])
        bad += say(fits, f"{d.get('code')}: места {n}:{start} в запросе нет")
        # если в замечании названо имя из запроса, место указывает на него; в ошибке разбора названо слово, после которого чего-то не хватает
        names = [x for x in re.findall(r"[\"«]([^\"»]+)[\"»]", str(d.get("message"))) if x in a.args["query"] and d.get("code") != "QueryParseError"]
        bad += say(not fits or not names or n != last or lines[n][start:end] in names, f"{d.get('code')}: место {n}:{start} указывает на «{lines[n][start:end] if fits else ''}», а не на {names}")
    for r in rows:
        if r.get("backend") == "platform" and a.body:
            sent = fake1c.reply("/validate-query", a.body)[1]
            bad += equal("ошибки платформы", r.get("errors") or [], sent["errors"]) + same("платформа", r, {"valid": sent["valid"]})
    bad += say(rows and ("connection" not in a.args or len(rows) == 2), f"проверок {len(rows)}")
    return bad + (equal("замечания в тексте", re.findall(r"(?m)^  \[(\w+)\]", a.text), [d.get("code") for d in found]) if not cut(a.data) and "усеч" not in a.text else [])


# ─────────────────────────── живая база ──────────────────────────────────────

def told(a: Answer) -> dict:
    """Что ответила поддельная база на последний запрос."""
    r = a.seen[-1] if a.seen else {}
    got = fake1c.reply(r["path"], r["body"] or {})[1] if r.get("mode") == "ok" else {}
    return got if isinstance(got, dict) else {}


def base(a: Answer, w: World) -> list[str]:
    d, sent = a.data, told(a)
    if not sent:
        return []
    odds = [f"{k}: {d[k]}, а база ответила {sent[k]}" for k in ("total", "context", "duration_ms", "success", "messages_truncated", "valid") if d.get(k) is not None and k in sent and d[k] != sent[k]]
    if odds or "valid" in sent and "compilation_status" in d:
        fine = "valid" not in sent or d.get("compilation_status") == ("valid" if sent["valid"] else "invalid") and bool(d.get("issues")) != sent["valid"]
        return odds + say(fine, f"compilation_status {d.get('compilation_status')}, замечаний {len(d.get('issues') or [])}, а база ответила {sent.get('valid')}")
    whole = not (d.get("budget_exhausted") or d.get("budget_hint") or "вывод усеч" in a.text or "max_output_tokens" in a.args)
    if "rows" in sent and "rows" in d:
        return say(d.get("columns") == sent["columns"], f"столбцы {d.get('columns')}, а база ответила {sent['columns']}") + equal("записи", d["rows"], sent["rows"], whole) + say(d.get("returned") == len(d["rows"]) and d.get("total", 0) >= len(d["rows"]), f"returned {d.get('returned')}, total {d.get('total')}, а записей {len(d['rows'])}")
    if "items" in sent:
        return equal("объекты", [{k: x.get(k) for k in ("name", "full_name", "synonym")} for x in d.get("items") or []], [{k: x[k] for k in ("name", "full_name", "synonym")} for x in sent["items"]], whole) + say(d.get("returned") == len(d.get("items") or []), f"returned {d.get('returned')}, а объектов {len(d.get('items') or [])}")
    if "Реквизиты" in sent:
        o = d.get("object") or {}
        bad = same("объект", o, {k: sent[k] for k in ("name", "full_name", "synonym")})
        for k in ("СтандартныеРеквизиты", "Реквизиты", "Измерения", "Ресурсы", "ТабличныеЧасти", "enum_values"):
            bad += equal(k, [{q: v for q, v in r.items() if q in ("name", "synonym", "type")} for r in o.get(k) or []], [{q: v for q, v in r.items() if q != "attributes"} for r in sent[k]], whole)
        return bad
    if "messages" in sent and whole:
        return equal("сообщения", [x.get("text") for x in d.get("messages") or []], [x["text"] for x in sent["messages"]]) + say("Первое\nВторое" in a.text and a.text.count("Первое") == 1, "сообщения в тексте не те")
    if "rows" in sent:  # таблица запроса; знак | внутри значения разбирает live.table
        cell = lambda v: "—" if v is None else str(v).lower() if isinstance(v, bool) else str(v).replace("\n", " ")  # noqa: E731
        rows, head = [r for r in a.text.split("\n") if r.startswith("|")][2:], re.search(r"\((\d+) записей", a.text)
        plain = lambda x: re.sub(r"[\\| ]+", " ", html.unescape(x)).strip()  # noqa: E731
        return equal("строки", map(plain, rows), [plain(" | ".join(map(cell, r))) for r in sent["rows"]], whole) + say(not whole or head and int(head[1]) == len(rows), f"в заголовке {head and head[1]} записей, а строк {len(rows)}")
    return []


def info(a: Answer, w: World) -> list[str]:
    """Сводка конфигурации: счётчики по видам складываются в общее число, остальное есть в Configuration.xml."""
    rows, text = re.findall(r"(?m)^- (\w.*?):(?: (.*))?$", a.text), html.unescape(w.texts["", "Configuration.xml"])
    count, main = {k: int(v) for k, v in rows if v.isdigit()}, len({(k, n) for k, n in w.things if (k, n) in w.main})
    norm_key = lambda t: re.sub(r"[\s-]", "", t).casefold()  # noqa: E731
    total = count.pop("Всего объектов метаданных", 0)
    bad = scalars("конфигурация", a.data.get("configuration"), text) + [f"повтор «{k}»" for k, n in Counter(norm_key(k) for k, _ in rows).items() if n > 1]
    bad += [f"{k}: {v or 'пустое значение'} нет в Configuration.xml" for k, v in rows if not v.isdigit() and (not v or v not in text)]
    if len(w.roots) > 1:
        return bad
    plain = {norm_key(t): n for t, n in count.items()}  # «HTTP-сервисы» и «Общие модули» - те же виды
    known = {t.casefold() for k in m.KINDS.values() for t in (k.ru, k.many)} | {"объектыметаданных", "регистры"}
    bad += [f"{k.many}: {plain[t]}, а их {len(w.names(k.en))}" for k in m.KINDS.values() for t in {k.ru.casefold(), k.many.casefold()} & plain.keys() if plain[t] != len(w.names(k.en))]
    strange, named, sums = {t: n for t, n in plain.items() if t not in known}, sum(n for t, n in plain.items() if t in known), {0}
    for n in strange.values():  # входит ли незнакомая строка в общее число, неизвестно: годится и так, и так
        sums |= {x + n for x in sums if x + n <= main}
    return bad + say(total - named in sums and total <= main, f"всего {total}, по видам {named}, в проекте {main}" + (f", незнакомые строки: {', '.join(sorted(strange))}" if strange else ""))


UNITS = {"metadata status": status, "graph status": status, "diagnostics status": status, "metadata info": info, "metadata form": form, "metadata template": template, "graph callers": graph, "graph callees": graph, "graph neighbors": graph, "graph node": graph_node, "graph source": graph_source, "graph overview": overview, "graph resolve": resolve,
         "references": references, "symbol_info": symbol, "outline": outline, "search search_code": search, "search list_platform": platform, "search find_docs": platform, "syntax_help": syntax, "event_log": base, "query execute": base, "execute run": base, "execute check": base}
RULED = {"diagnostics file": findings, "diagnostics snippet": findings, "diagnostics workspace": aggregates, "diagnostics catalog": catalog, "query validate": validate}


def wrong(a: Answer, w: World, rules: set[str] = frozenset()) -> list[str]:  # type: ignore[assignment]
    """Что в ответе не так. Пустой список: каждая строка из эталона, повторов и пустых полей нет, числа верные."""
    if not a.ok:
        return []
    if a.soft in ("not_found", "ambiguous") and "candidates" not in a.data and "lookup" not in a.data:
        return same("отказ", {**a.data, **a.result}, {k: a.args.get(k) for k in ("id", "symbol", "query")})
    out = []
    if len(w.roots) > 1:
        out += w.torn_names(a.full())
        a = copy.copy(a)
        a.args, a.text, a.sc = map(w.flat, (a.args, a.text, a.sc))
    if a.text.lstrip()[:1] != "{":  # на месте пустого значения в строке остаётся лишний пробел: «- Имя  [ObjectBelonging=Adopted]»
        a = copy.copy(a)
        a.text = re.sub(r"(?m)(?<=[^\s-]) +$|(?<=\S) +(?= )", "", a.text)
    if a.sc is not None and a.text.lstrip()[:1] == "{" and json.loads(a.text) != a.sc:
        out.append("текст и structuredContent - разные ответы")
    live = bool(a.seen) and a.tool in ("metadata tree", "metadata object")
    if a.tool in ("metadata tree", "metadata object"):
        out += base(a, w) if live else tree(a, w) if a.tool.endswith("tree") else card(a, w)
    elif a.tool in RULED:
        out += RULED[a.tool](a, w, rules)
    elif a.tool in UNITS:
        out += UNITS[a.tool](a, w)
    return out + unasked(a, w) + list(walk(w, a.data))


@functools.lru_cache(None)
def worlds() -> dict[str, World]:
    """Проекты стендов. У стенда debug своего нет: его ответы проверяет debugger.py."""
    main = World(("", m.dump_files()))
    return {**dict.fromkeys(("dump", "live", "faults", "ref", "rules"), main), "ext": World(("", m.dump_files()), (ROOT, m.extension_files())), "odd": World(("", stands.odd_files()))}


LISTLESS = ("its_help", "execute eval", "search search_docs", "source_pause")  # в этих ответах списков нет


def strict(a: Answer) -> list[str]:
    """wrong() для проверки, которая сама называет сбой: sweep этот ответ пропустит."""
    a.judged = True
    return wrong(a, worlds()[a.stand])


def codes(lab: Lab) -> set[str]:
    """Правила этой версии."""
    return {e["code"] for a in list(lab.calls.values()) if a.tool == "diagnostics catalog" and a.stand == "rules" and a.ok for e in a.data.get("entries") or []}


COMPARED = ("graph callers", "graph callees", "graph neighbors", "diagnostics file", "diagnostics snippet")
SHOWN = {"limit", "max_output_tokens", "max_nodes", "max_findings", "max_call_sites", "call_sites", "detail"}  # меняют показанное, но не найденное


def across(lab: Lab) -> None:
    """Ответы одного прогона друг с другом: ошибка в счётчике урезанного ответа и в самой сводке по одному ответу не видна."""
    said: dict[tuple[str, str], set[str]] = {}
    calls = [a for a in list(lab.calls.values()) if a.ok and a.stand in worlds() and a.stand != "faults"]
    for a in calls:
        if a.result.get("total_is_lower_bound") or a.result.get("total_exact") is False:  # сам ответ говорит, что посчитал не всё
            continue
        for k in {"total", "counts", "in_total", "out_total", "by_kind", "by_provenance"} & a.result.keys() if a.tool in COMPARED else ():
            asked = json.dumps([a.stand, {p: v for p, v in (a.args or {}).items() if p not in SHOWN}, k], ensure_ascii=False, sort_keys=True)
            said.setdefault((a.tool, asked), set()).add(json.dumps(a.result[k], sort_keys=True))
    for tool in COMPARED:
        bad = [f"{asked}: {' и '.join(sorted(v))}" for (t, asked), v in said.items() if t == tool and len(v) > 1]
        lab.add(f"rows.{tool}.numbers", f"{tool}: счётчики не зависят от предела", not bad, tool=tool, cause="rows", expected="при другом max_nodes, max_findings или max_output_tokens числа те же", actual="\n".join(bad[:12]))
    texts = {a.tool: a.text for a in calls if a.stand == "dump" and set(a.args or {}) <= {"action"}}
    total, table = re.findall(r"(?m)^- Всего объектов метаданных: (\d+)$", texts.get("metadata info", "")), re.findall(r"(?m)^\| \w+ \| (\d+) \|$", texts.get("metadata tree", ""))
    lab.add("rows.metadata.totals", "Сводка и дерево называют одно число объектов", not total or not table or int(total[0]) == sum(map(int, table)), tool="metadata info", cause="rows", expected="сумма по видам из metadata tree", actual=f"в сводке {total}, в дереве {sum(map(int, table))}")


def sweep(lab: Lab) -> None:
    """Все ответы прогона, которые не разобрала своя проверка. Карточки и символы делятся по видам объектов: ошибка одного вида не должна закрывать остальные."""
    groups: dict[str, list[Answer]] = {}
    for a in list(lab.calls.values()):
        if a.stand in worlds() and a.stand != "faults" and a.tool not in LISTLESS and not a.judged:
            en = next((k.en for k in m.KINDS.values() if str((a.args or {}).get("object_type") or str((a.args or {}).get("symbol")).split(".")[0]).casefold() in (k.en.casefold(), k.ru.casefold())), "") if a.stand == "dump" and a.tool in ("metadata object", "symbol_info") else ""
            groups.setdefault(".".join(["rows", a.tool, a.stand, *([en] if en else [])]), []).append(a)
    rules = codes(lab)
    for cid, answers in sorted(groups.items()):
        bad = []
        for a in answers:
            try:
                bad += [(a, w) for w in wrong(a, worlds()[a.stand], rules)]
            except Exception as exc:  # noqa: BLE001 - форма ответа другая
                bad.append((a, f"строки не разобрать, {type(exc).__name__}: {exc}"))
        said = list(dict.fromkeys(w for _, w in bad))
        lab.add(cid, f"{answers[0].tool}, {cid.split('.', 2)[2]}: строки сходятся с эталоном", not bad, tool=answers[0].tool, cause="rows", call=bad[0][0] if bad else None, expected="то, что есть в проекте: без лишних, пропавших и повторных строк, известные поля заполнены и верны, числа сходятся со строками",
                actual="\n".join(said[:12]) + f"\n\n{bad[0][0].short(700)}" if bad else "")
