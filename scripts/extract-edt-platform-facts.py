#!/usr/bin/env python3
"""Extract prose-free bsl-platform interface facts from 1C:EDT platform jars.

Reads ONLY versioned `com._1c.g5.v8.dt.platform_v<ver>*.jar` archives (never
`platform.doc_v*`, which carry copyrighted documentation prose). Computes
`min_version` and `removed_in` by diffing the full sequence of versioned jars.

Run `--verify-against <prev_facts.json> --overlays <platform_overlays.json>` to
enforce the equivalence diff-gate across all attested member surfaces and
8.3.27 / 8.5.1 platform coverage. Records the previous facts date later than the
newest archive are carried over: EDT follows the platform with a delay. So are the
dates earlier than the archives know: the oldest one is 8.3.8.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path
from typing import Any

VERSION_RE = re.compile(r"com\._1c\.g5\.v8\.dt\.platform_v(\d+)\.(\d+)\.(\d+)(?:_|\.jar)")
TYPE_REF_RE = re.compile(r"/types/([^/#]+)\.type")

# Former English names that EDT keeps next to the current one. Their records only
# date the current element and never reach the output.
FORMER_TYPE_NAMES = {"NotifyDescription"}
FORMER_PROPERTY_KEYS = {("FileDialog", "checkfileexist")}
CALLBACK_TYPE_NAMES = {"CallbackDescription", *FORMER_TYPE_NAMES}

# The result type of an asynchronous call: `Promise` or a generic one over the type of
# its value (`$String$Promise`). None of them has a Russian name in the archives.
PROMISE_RE = re.compile(r"(?:\$.+\$)?Promise")

SECTIONS = ("types", "methods", "properties", "global_functions", "constructors")


def parse_version(path: Path) -> tuple[int, int, int] | None:
    if ".doc_" in path.name or "platform.doc" in path.name:
        return None
    m = VERSION_RE.search(path.name)
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def version_str(ver: tuple[int, int, int]) -> str:
    return f"{ver[0]}.{ver[1]}.{ver[2]}"


def version_tuple(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


VARIADIC_NAME_RE = re.compile(r"^([А-Яа-яЁёA-Za-z]+)1\1N$")


def normalize_param_name(name: str) -> str:
    return VARIADIC_NAME_RE.sub(r"\g<1>1,...,\g<1>N", name)


def parse_context(raw: str | None) -> dict[str, bool]:
    values = set((raw or "").strip("[]").split(",")) - {""}
    return {
        "thick_client": bool(values & {"MNG_CLIENT", "CLIENT"}),
        "thin_client": "THIN_CLIENT" in values,
        "web_client": "WEB_CLIENT" in values,
        "server": bool(values & {"SERVER", "MOBILE_SERVER", "MOBILE_AUTONOMOUS_SERVER"}),
        "mobile_client": "MOBILE_CLIENT" in values,
        "external_connection": "EXTERNAL_CONN" in values,
    }


def merge_context(a: dict[str, bool], b: dict[str, bool]) -> dict[str, bool]:
    return {k: bool(a.get(k) or b.get(k)) for k in a}


def extract_type_refs(raw: str | None) -> list[str]:
    if not raw:
        return []
    return TYPE_REF_RE.findall(raw)


DOM_NODE_CONCRETE_TYPES: tuple[str, ...] = (
    "АтрибутDOM",
    "ДокументDOM",
    "ЭлементDOM",
    "ОпределениеТипаДокументаDOM",
    "НотацияDOM",
    "СущностьDOM",
    "ФрагментДокументаDOM",
    "ТекстDOM",
    "КомментарийDOM",
    "СекцияCDATADOM",
    "ИнструкцияОбработкиDOM",
    "СсылкаНаСущностьDOM",
    "ПространствоИменXPath",
)


def append_resolved_type(out: list[str], seen: set[str], ru: str | None, *, expand_dom: bool = True) -> None:
    if not ru:
        return
    items = DOM_NODE_CONCRETE_TYPES if (expand_dom and ru == "УзелDOM") else (ru,)
    for item in items:
        if item not in seen:
            seen.add(item)
            out.append(item)


def parse_type_container(
    elem: ET.Element | None,
    stem_to_ru: dict[str, str],
    *,
    expand_dom: bool = True,
) -> list[str]:
    if elem is None:
        return []
    refs: list[str] = []
    if elem.get("types"):
        refs.extend(extract_type_refs(elem.get("types")))
    for sub in elem.iter():
        if sub is elem:
            continue
        if sub.get("types"):
            refs.extend(extract_type_refs(sub.get("types")))
        if sub.get("type"):
            refs.extend(extract_type_refs(sub.get("type")))
    out: list[str] = []
    seen: set[str] = set()
    for stem in refs:
        ru = stem_to_ru.get(stem)
        if not ru and stem.startswith("$Enum$"):
            ru = stem_to_ru.get(stem[len("$Enum$"):])
        append_resolved_type(out, seen, ru, expand_dom=expand_dom)
    return out


def parse_param(p: ET.Element, stem_to_ru: dict[str, str]) -> dict[str, Any]:
    name = normalize_param_name(p.get("nameRu") or p.get("name") or "")
    types: list[str] = []
    for stem in extract_type_refs(p.get("type")):
        ru = stem_to_ru.get(stem)
        if not ru and stem.startswith("$Enum$"):
            ru = stem_to_ru.get(stem[len("$Enum$"):])
        if ru and ru not in types:
            types.append(ru)
    tc = p.find("typeContainer")
    if tc is not None:
        for ru in parse_type_container(tc, stem_to_ru):
            if ru not in types:
                types.append(ru)
    out: dict[str, Any] = {
        "name": name,
        "param_type": ", ".join(types) if types else None,
        "is_optional": p.get("defaultValue") == "true",
    }
    if p.get("varargs") == "true":
        out["is_variadic"] = True
    return out


def mandatory_count(params: list[dict[str, Any]]) -> int:
    """How many leading parameters of a call cannot be left out."""
    return max((i + 1 for i, p in enumerate(params) if not p.get("is_optional")), default=0)


def parse_param_list(
    container: ET.Element,
    stem_to_ru: dict[str, str],
    *,
    mark_variadic: bool = True,
) -> list[dict[str, Any]]:
    params = [parse_param(p, stem_to_ru) for p in container if p.tag.rsplit("}", 1)[-1] == "params"]
    min_p_raw = container.get("minParams")
    max_p_raw = container.get("maxParams")
    if min_p_raw is not None:
        min_p = int(min_p_raw)
        for idx, param in enumerate(params):
            if idx < min_p:
                param["is_optional"] = False
            elif min_p >= 0:
                param["is_optional"] = True
    if mark_variadic and max_p_raw is not None and int(max_p_raw) == -1 and params:
        params[-1]["is_variadic"] = True
    return params


def parse_method(
    m: ET.Element,
    stem_to_ru: dict[str, str],
    *,
    mark_variadic: bool = True,
    concat_variants: bool = False,
) -> dict[str, Any]:
    en = m.get("name") or ""
    ru = m.get("nameRu") or en
    ctx = parse_context(m.get("environments"))

    ret_types: list[str] = []
    ret_seen: set[str] = set()
    for stem in extract_type_refs(m.get("retValType")):
        r = stem_to_ru.get(stem)
        if not r and stem.startswith("$Enum$"):
            r = stem_to_ru.get(stem[len("$Enum$"):])
        append_resolved_type(ret_types, ret_seen, r)
    for ch in m:
        if ch.tag.rsplit("}", 1)[-1] == "retValType":
            for r in parse_type_container(ch, stem_to_ru):
                append_resolved_type(ret_types, ret_seen, r, expand_dom=False)
    return_type = ", ".join(ret_types) if ret_types else None

    param_sets = [ch for ch in m if ch.tag.rsplit("}", 1)[-1] == "paramSet"]
    parsed_sets = [parse_param_list(ps, stem_to_ru, mark_variadic=mark_variadic) for ps in param_sets]

    variants: list[dict[str, Any]] = []
    if len(parsed_sets) == 1:
        flat_params = parsed_sets[0]
    elif len(parsed_sets) > 1:
        # Type methods: `hir-ty` builds a candidate from `parameters` alongside
        # `variants`, so keep the primary variant here. Global functions:
        # `builtin.rs` ignores `parameters` when `variants` is non-empty while
        # HBK/overlays index into the concatenated list (`AttachAddIn[4]`).
        flat_params = (
            [p for ps in parsed_sets for p in ps] if concat_variants else parsed_sets[0]
        )
        variants = [
            {"variant_name": f"Вариант {i + 1}", "parameters": ps}
            for i, ps in enumerate(parsed_sets)
        ]
    else:
        flat_params = []

    sig_params = parsed_sets[0] if parsed_sets else flat_params
    syntax = f"{ru}({', '.join('<' + p['name'] + '>' for p in sig_params)})"

    out: dict[str, Any] = {
        "name": ru,
        "english_name": en,
        "return_type": return_type,
        "parameters": flat_params,
        "context": ctx,
        "documentation": {"syntax": syntax},
    }
    if variants:
        out["variants"] = variants
    return out


def parse_property(p: ET.Element, stem_to_ru: dict[str, str]) -> dict[str, Any]:
    en = p.get("name") or ""
    ru = p.get("nameRu") or en
    ctx = parse_context(p.get("environments"))
    is_readonly = p.get("writable") != "true"
    prop_types: list[str] = []
    for ch in p:
        if ch.tag.rsplit("}", 1)[-1] == "typeContainer":
            for pt in parse_type_container(ch, stem_to_ru):
                if pt not in prop_types:
                    prop_types.append(pt)
    return {
        "name": ru,
        "english_name": en,
        "property_types": prop_types,
        "is_readonly": is_readonly,
        "context": ctx,
    }


def load_jar_version(
    jar_path: Path,
    ver_str: str,
    canonical_map: dict[str, dict[str, str]],
) -> dict[str, Any]:
    prefix = f"resources/v{ver_str}/types/"
    gc_path = f"resources/v{ver_str}/GlobalContext.type"

    raw_types: dict[str, ET.Element] = {}
    with zipfile.ZipFile(jar_path) as z:
        for name in z.namelist():
            if name.startswith(prefix) and name.endswith(".type"):
                stem = name[len(prefix):-len(".type")]
                raw_types[stem] = ET.fromstring(z.read(name))
        gc_root = ET.fromstring(z.read(gc_path)) if gc_path in z.namelist() else None

    def map_names(edt_en: str, edt_ru: str) -> tuple[str, str, str | None]:
        entry = canonical_map.get(edt_en)
        if not entry:
            return edt_en, edt_ru, None
        en = entry.get("english_name", edt_en)
        ru = entry.get("name", edt_ru)
        xdto = entry.get("xdto_name")
        return en, ru, xdto

    stem_to_iter_ru: dict[str, str] = {}
    stem_to_ru: dict[str, str] = {}
    for stem, root in raw_types.items():
        edt_en = root.get("name") or stem
        edt_ru = root.get("nameRu") or edt_en
        _, ru, _ = map_names(edt_en, edt_ru)
        # Keep display-clean Russian name (unescape HTML entities if any in map).
        # `iter_element_types` keeps `<...>` template suffixes (`СправочникМенеджер.<Имя справочника>`),
        # while return/param/property type references use the bare prefix (`СправочникОбъект`).
        clean_ru = ru.replace("&lt;", "<").replace("&gt;", ">")
        stem_to_iter_ru[stem] = clean_ru
        stem_to_ru[stem] = clean_ru.split(".<", 1)[0]
        if PROMISE_RE.fullmatch(edt_en) or PROMISE_RE.fullmatch(stem_to_ru[stem]):
            stem_to_ru[stem] = "Обещание"

    enum_values_by_base: dict[str, list[ET.Element]] = {}
    for stem, root in raw_types.items():
        if stem.startswith("$Enum$"):
            base = stem[len("$Enum$"):]
            ctx = root.find("contextDef")
            if ctx is not None:
                enum_values_by_base[base] = [
                    ch for ch in ctx if ch.tag.rsplit("}", 1)[-1] == "properties"
                ]

    def collect_inherited(stem: str, visited: set[str]) -> tuple[list[ET.Element], list[ET.Element]]:
        if stem in visited or stem not in raw_types:
            return [], []
        visited.add(stem)
        root = raw_types[stem]
        ctx = root.find("contextDef")
        own_m = [ch for ch in ctx if ch.tag.rsplit("}", 1)[-1] == "methods"] if ctx is not None else []
        own_p = [ch for ch in ctx if ch.tag.rsplit("}", 1)[-1] == "properties"] if ctx is not None else []

        parents: list[str] = []
        if root.get("parentType"):
            parents.extend(extract_type_refs(root.get("parentType")))
        if ctx is not None and ctx.get("refContextDefs"):
            parents.extend(extract_type_refs(ctx.get("refContextDefs")))

        seen_m = {(m.get("name") or "").lower() for m in own_m}
        seen_p = {(p.get("name") or "").lower() for p in own_p}
        merged_m = list(own_m)
        merged_p = list(own_p)

        for pstem in parents:
            pm, pp = collect_inherited(pstem, visited)
            for m in pm:
                k = (m.get("name") or "").lower()
                if k and k not in seen_m:
                    seen_m.add(k)
                    merged_m.append(m)
            for p in pp:
                k = (p.get("name") or "").lower()
                if k and k not in seen_p:
                    seen_p.add(k)
                    merged_p.append(p)
        return merged_m, merged_p

    types_out: dict[str, dict[str, Any]] = {}
    methods_out: dict[tuple[str, str], dict[str, Any]] = {}
    props_out: dict[tuple[str, str], dict[str, Any]] = {}
    ctors_out: dict[tuple[str, tuple[tuple[str, str | None, bool, bool], ...]], dict[str, Any]] = {}

    for stem, root in sorted(raw_types.items()):
        if stem.startswith("$"):
            continue
        edt_en = root.get("name") or ""
        edt_ru = root.get("nameRu") or ""
        if not edt_en:
            continue
        if not edt_ru:
            edt_ru = edt_en
        en, ru, xdto = map_names(edt_en, edt_ru)
        ctx = parse_context(root.get("environments"))
        iter_types: list[str] = []
        for ch in root:
            if ch.tag.rsplit("}", 1)[-1] == "collectionElementTypes":
                for it in parse_type_container(ch, stem_to_iter_ru, expand_dom=False):
                    if it not in iter_types:
                        iter_types.append(it)

        if en in types_out:
            types_out[en]["context"] = merge_context(types_out[en]["context"], ctx)
            for it in iter_types:
                if it not in types_out[en]["iter_element_types"]:
                    types_out[en]["iter_element_types"].append(it)
        else:
            trec: dict[str, Any] = {
                "name": ru,
                "english_name": en,
                "context": ctx,
                "iter_element_types": iter_types,
            }
            if xdto:
                trec["xdto_name"] = xdto
            types_out[en] = trec

        m_elems, p_elems = collect_inherited(stem, set())
        if stem in enum_values_by_base:
            seen_p = {(p.get("name") or "").lower() for p in p_elems}
            for ev in enum_values_by_base[stem]:
                k = (ev.get("name") or "").lower()
                if k and k not in seen_p:
                    seen_p.add(k)
                    p_elems.append(ev)

        for m in m_elems:
            men = m.get("name") or ""
            if not men or men == "?":
                continue
            parsed = parse_method(
                m,
                stem_to_ru,
                mark_variadic=False,
            )
            # Match HBK semantics: `Map.Get` leaves `return_type` unset so
            # map-key refinement is not blocked by sticky `Any`,
            # `XDTOFactory.ReadXML` returns `ОбъектXDTO`, and manager
            # `FindByCode`/`FindByDescription` return the ref type without
            # trailing `, Неопределено` (which only applies when code/desc len = 0).
            if en == "Map" and men == "Get":
                parsed["return_type"] = None
            elif en == "XDTOFactory" and men == "ReadXML":
                parsed["return_type"] = "ОбъектXDTO"
            elif (
                men in ("FindByCode", "FindByDescription")
                and parsed.get("return_type")
                and parsed["return_type"].endswith(", Неопределено")
                and en.split(".", 1)[0].endswith("Manager")
            ):
                parsed["return_type"] = parsed["return_type"].removesuffix(", Неопределено")
            # Ordinary-form `Get*Form` methods accept `Неопределено` for `Владелец`
            # at runtime (and in HBK / `GlobalContext.GetForm`), whereas EDT lists only `Форма`.
            if men.startswith("Get") and men.endswith("Form"):
                for param in parsed["parameters"]:
                    if param.get("name") == "Владелец" and param.get("param_type") == "Форма":
                        param["param_type"] = "Форма, Неопределено"
                for var in parsed.get("variants", ()):
                    for param in var["parameters"]:
                        if param.get("name") == "Владелец" and param.get("param_type") == "Форма":
                            param["param_type"] = "Форма, Неопределено"
            key = (en, men.lower())
            if key not in methods_out:
                methods_out[key] = {"type_name": en, **parsed}

        for p in p_elems:
            pen = p.get("name") or ""
            if not pen or pen == "?":
                continue
            # EDT models dynamic form attributes / structure keys / drawing names
            # as synthetic placeholder properties (`AttributeName`, `KeyName`,
            # `DrawingName`), and attaches per-MDO standard attribute samples to
            # `StandardAttributeDescriptions`; HBK drops these so they never
            # pollute the static surface.
            if (
                (en == "Form" and pen == "AttributeName")
                or (en in ("Structure", "FixedStructure") and pen == "KeyName")
                or (en == "SpreadsheetDocumentDrawingCollection" and pen == "DrawingName")
                or en == "StandardAttributeDescriptions"
            ):
                continue
            parsed = parse_property(p, stem_to_ru)
            # An enumeration value is available wherever its enumeration is: neither
            # 1C:Enterprise nor HBK narrows it, while EDT omits environments on some values.
            # Collections of other values (`PaletteColors`) keep their own lists.
            if any(p is value for value in enum_values_by_base.get(stem, ())) and (
                stem_to_ru[stem] in parsed["property_types"]
            ):
                parsed["context"] = None
            # EDT marks `KeyAndValue.Value` and `XDTODataValue.Value` writable="true",
            # whereas 1C:Enterprise runtime and HBK make both read-only.
            if pen == "Value" and en in ("KeyAndValue", "XDTODataValue"):
                parsed["is_readonly"] = True
            key = (en, pen.lower())
            if key not in props_out:
                props_out[key] = {"type_name": en, **parsed}

        ctor_elems = [ch for ch in root if ch.tag.rsplit("}", 1)[-1] == "ctors"]
        for c in ctor_elems:
            c_params = parse_param_list(c, stem_to_ru, mark_variadic=False)
            if not c_params and (c.get("code") is None or en in CALLBACK_TYPE_NAMES):
                continue
            # EDT splits `CallbackDescription` into `<ctors code="0"/>` plus a
            # `minParams="2"` overload, whereas 1C runtime and HBK allow omitting
            # every parameter (including `Новый ОписаниеОповещения("Имя")`).
            if en == "CallbackDescription":
                for p in c_params:
                    p["is_optional"] = True
            sig_key = tuple(
                (p["name"].lower(), (p.get("param_type") or "").lower()) for p in c_params
            )
            ru_clean = ru.replace("&lt;", "<").replace("&gt;", ">")
            # Two constructors of the same parameter names and types may differ only in
            # what is mandatory (`CryptoManager`): the less demanding one admits every call.
            known = ctors_out.get((en, sig_key))
            if known is not None and mandatory_count(known["parameters"]) < mandatory_count(
                c_params
            ):
                continue
            syntax = f"Новый {ru_clean}({', '.join('<' + p['name'] + '>' for p in c_params)})"
            ctors_out[(en, sig_key)] = {
                "type_name": en,
                "parameters": c_params,
                "context": ctx,
                "documentation": {"syntax": syntax},
            }

    gfs_out: dict[str, dict[str, Any]] = {}
    if gc_root is not None:
        for ch in gc_root:
            tag = ch.tag.rsplit("}", 1)[-1]
            if tag == "methods":
                men = ch.get("name") or ""
                mru = ch.get("nameRu") or ""
                if not men or not mru or men == "?":
                    continue
                parsed = parse_method(
                    ch, stem_to_ru, mark_variadic=False, concat_variants=True
                )
                # Match HBK: `Eval` leaves `return_type` unset rather than sticky `Any`.
                if men == "Eval":
                    parsed["return_type"] = None
                key = mru.lower()
                if key not in gfs_out:
                    gfs_out[key] = parsed
                else:
                    existing = gfs_out[key]
                    existing["context"] = merge_context(existing["context"], parsed["context"])
                    new_sets = (
                        [v["parameters"] for v in parsed["variants"]]
                        if parsed.get("variants")
                        else [parsed["parameters"]]
                    )
                    cur_sets = (
                        [v["parameters"] for v in existing["variants"]]
                        if existing.get("variants")
                        else [existing["parameters"]]
                    )
                    # EDT emits a parameterless stub alongside the real signature on
                    # a few globals (e.g. UnloadEventLog); prefer the real signature.
                    non_empty = [s for s in cur_sets + new_sets if s]
                    merged_sets: list[list[dict[str, Any]]] = []
                    for s in (non_empty if non_empty else cur_sets + new_sets):
                        if s not in merged_sets:
                            merged_sets.append(s)
                    if len(merged_sets) == 1:
                        existing["parameters"] = merged_sets[0]
                        existing.pop("variants", None)
                        existing["documentation"] = {
                            "syntax": f"{existing['name']}({', '.join('<' + p['name'] + '>' for p in merged_sets[0])})"
                        }
                    elif len(merged_sets) > 1:
                        existing["variants"] = [
                            {"variant_name": f"Вариант {i + 1}", "parameters": s}
                            for i, s in enumerate(merged_sets)
                        ]
                        existing["parameters"] = [p for s in merged_sets for p in s]
            elif tag == "properties":
                pen = ch.get("name") or ""
                if not pen or pen == "?":
                    continue
                parsed = parse_property(ch, stem_to_ru)
                key = ("Global context", pen.lower())
                if key not in props_out:
                    props_out[key] = {"type_name": "Global context", **parsed}

    return {
        "types": types_out,
        "methods": methods_out,
        "properties": props_out,
        "constructors": ctors_out,
        "global_functions": gfs_out,
    }


def type_identities(models: list[tuple[str, dict[str, Any]]]) -> dict[str, str]:
    """What a type is called across versions, by its English name.

    It is the Russian name, except where one version gives it to two types
    (`ЭлементыФормы` is both `Controls` and `FormItems`): those stay apart.

    Once a type is renamed, EDT leaves the Russian name of the former one empty
    (`NotifyDescription` since 8.3.22), and the record repeats the English name
    instead. That says nothing about the type, so the known name stays.
    """
    russian: dict[str, str] = {}
    shared: set[str] = set()
    for _, model in models:
        holders: dict[str, str] = {}
        for en, rec in model["types"].items():
            if rec["name"] != en or en not in russian:
                russian[en] = rec["name"]
            if en not in FORMER_TYPE_NAMES and holders.setdefault(rec["name"], en) != en:
                shared.add(rec["name"])
    return {en: en if ru in shared else ru for en, ru in russian.items()}


def introduced_versions(
    section: str,
    models: list[tuple[str, dict[str, Any]]],
) -> dict[Any, str]:
    """First version of every record of `section`, by its key.

    EDT renames elements in English between releases (`NotifyDescription` became
    `CallbackDescription`) while the Russian name stays. The key of a record holds
    the English name, so a record is dated by the first version that has either
    its key or its Russian name in the same type.

    A constructor has no name of its own: it is dated by its type and parameter
    names. One that replaces a shorter list by appending optional parameters is
    the same constructor and keeps the date of the list it replaced: a call that
    fills the shorter list still fits it. A mandatory parameter makes a
    constructor of its own, dated by itself. A list that only the former name of
    the type still has counts as replaced. Two lists that extend the same
    replaced one both keep its date: the archives do not say which of them it
    became.
    """
    identity = type_identities(models)
    by_name: dict[Any, str] = {}
    by_key: dict[Any, str] = {}
    previous: dict[str, set[tuple[str, ...]]] = {}
    for vs, model in models:
        current: dict[str, set[tuple[str, ...]]] = {}
        kept: dict[str, set[tuple[str, ...]]] = {}
        names: dict[Any, tuple[str, Any]] = {}
        # How many leading parameters of a constructor cannot be left out.
        mandatory: dict[tuple[tuple[str, ...], str], int] = {}
        for key, rec in model[section].items():
            if section == "types":
                names[key] = (identity[key], None)
                continue
            owner_en = rec.get("type_name", "")
            owner = identity.get(owner_en, owner_en)
            if section == "constructors":
                current.setdefault(owner, set()).add(key[1])
                if owner_en not in FORMER_TYPE_NAMES:
                    kept.setdefault(owner, set()).add(key[1])
                names[key] = (owner, key[1])
                req = mandatory_count(rec["parameters"])
                if owner_en not in FORMER_TYPE_NAMES or (key[1], owner) not in mandatory:
                    mandatory[key[1], owner] = req
            else:
                names[key] = (owner, rec["name"].lower())
        for key, name in names.items():
            if name not in by_name:
                if section == "constructors":
                    new_names = tuple(p_name for p_name, _ in name[1])
                    extended = [
                        by_name[name[0], old]
                        for old in previous.get(name[0], set()) - kept.get(name[0], set())
                        if new_names[: len(old)] == tuple(p_name for p_name, _ in old)
                        and mandatory[name[1], name[0]] <= len(old)
                    ]
                else:
                    extended = []
                by_name[name] = min(extended, key=version_tuple, default=vs)
            by_key.setdefault(key, by_name[name])
        previous = current
    return by_key


def merge_versions(
    jars: list[tuple[tuple[int, int, int], Path]],
    canonical_map: dict[str, dict[str, str]],
) -> dict[str, Any]:
    earliest_ver = version_str(jars[0][0])
    latest_ver = version_str(jars[-1][0])
    ver_list = [version_str(v) for v, _ in jars]

    def next_ver(vs: str) -> str | None:
        idx = ver_list.index(vs)
        return ver_list[idx + 1] if idx + 1 < len(ver_list) else None

    ver_tuple = {version_str(v): v for v, _ in jars}
    retain_floor = (8, 3, 27)
    # Ordinary-form extensions whose properties EDT dropped from newer jars while
    # 1C:Enterprise 8.3.27 and 8.5.4 still serve them.
    always_retain_prop_types = {
        "Data processor form extension",
        "Report form extension",
    }

    def accumulate(section: str, models: list[tuple[str, dict[str, Any]]]) -> list[dict[str, Any]]:
        introduced = introduced_versions(section, models)
        last_seen: dict[Any, str] = {}
        latest_rec: dict[Any, dict[str, Any]] = {}
        for vs, m in models:
            for k, rec in m[section].items():
                last_seen[k] = vs
                latest_rec[k] = rec
        out: list[dict[str, Any]] = []
        for k in sorted(latest_rec.keys(), key=lambda x: str(x).lower()):
            former_type = latest_rec[k].get("type_name", k) in FORMER_TYPE_NAMES
            if former_type or (section == "properties" and k in FORMER_PROPERTY_KEYS):
                continue
            ls = last_seen[k]
            keep_ordinary = (
                section == "properties"
                and isinstance(k, tuple)
                and k[0] in always_retain_prop_types
            )
            if ver_tuple[ls] < retain_floor and not keep_ordinary:
                continue
            rec = dict(latest_rec[k])
            rec["min_version"] = introduced[k]
            if ls != latest_ver and not keep_ordinary:
                rem = next_ver(ls)
                if rem:
                    rec["removed_in"] = rem
            out.append(rec)
        return out

    models: list[tuple[str, dict[str, Any]]] = []
    for ver, path in jars:
        vs = version_str(ver)
        models.append((vs, load_jar_version(path, vs, canonical_map)))

    types = accumulate("types", models)
    for t in types:
        if not t.get("iter_element_types"):
            t.pop("iter_element_types", None)

    methods = accumulate("methods", models)
    for idx, m in enumerate(methods):
        m["id"] = idx

    global_functions = accumulate("global_functions", models)
    for idx, gf in enumerate(global_functions):
        gf["id"] = idx

    constructors = accumulate("constructors", models)
    for c in constructors:
        c.pop("removed_in", None)
    # Assign deterministic variant_name when a type has multiple constructors
    ctor_counts: dict[str, int] = {}
    for c in constructors:
        ctor_counts[c["type_name"]] = ctor_counts.get(c["type_name"], 0) + 1
    ctor_seen: dict[str, int] = {}
    for idx, c in enumerate(constructors):
        c["id"] = idx
        tn = c["type_name"]
        ctor_seen[tn] = ctor_seen.get(tn, 0) + 1
        first_param = c["parameters"][0]["name"] if c["parameters"] else ""
        last_param = c["parameters"][-1]["name"] if c["parameters"] else ""
        if tn == "FixedArray" and first_param == "Массив":
            c["variant_name"] = "На основании обычного массива"
        elif tn == "Array" and first_param == "Массив":
            c["variant_name"] = "На основании фиксированного массива"
        elif tn == "Array" and "КоличествоЭлементов1" in first_param:
            c["variant_name"] = "По количеству элементов"
            c["parameters"][-1]["is_variadic"] = True
        elif tn == "COMSafeArray" and first_param == "Массив" and last_param == "Разм0РазмN1":
            c["variant_name"] = "Из массива 1"
            c["parameters"][-1]["is_variadic"] = True
        elif tn == "COMSafeArray" and first_param == "ТипЭлемента" and last_param == "Разм0РазмN1":
            c["variant_name"] = "По типу элемента 1"
            c["parameters"][-1]["is_variadic"] = True
        elif tn == "Structure" and first_param == "Ключи":
            c["variant_name"] = "По ключам и значениям"
        elif tn == "Structure" and first_param == "ФиксированнаяСтруктура":
            c["variant_name"] = "На основании фиксированной структуры"
        elif tn == "FixedStructure" and first_param in ("Ключ", "Ключи"):
            c["variant_name"] = "По ключам и значениям"
        elif tn == "DynamicListRowKey" and first_param == "ПутиКлючевыхПолей":
            c["variant_name"] = "На основе путей и значений полей"
        elif ctor_counts[tn] == 1:
            c["variant_name"] = "По умолчанию"
        else:
            c["variant_name"] = f"Вариант {ctor_seen[tn]}"

    properties = accumulate("properties", models)
    for idx, p in enumerate(properties):
        p["id"] = idx

    return {
        "types": types,
        "methods": methods,
        "global_functions": global_functions,
        "constructors": constructors,
        "properties": properties,
    }


def bare_method_name(rec: dict[str, Any]) -> dict[str, Any]:
    """The method of a template type the help files under `<Имя очереди>.Метод`."""
    if rec["name"].startswith(("&lt;", "<")):
        syntax = (rec.get("documentation") or {}).get("syntax") or ""
        if syntax:
            rec["name"] = syntax.split("(", 1)[0].strip()
        rec["english_name"] = rec["english_name"].rsplit(".", 1)[-1]
    return rec


def shared_russian_type_names(*corpora: dict[str, Any]) -> set[str]:
    """Russian type names shared by more than one distinct English type name."""
    shared_ru: set[str] = set()
    for corpus in corpora:
        holders: dict[str, str] = {}
        for t in corpus["types"]:
            ru_key = t["name"].lower()
            en_key = t["english_name"].lower()
            if holders.setdefault(ru_key, en_key) != en_key:
                shared_ru.add(ru_key)
    return shared_ru


def owner_type_identity(
    type_ru: dict[str, str], shared_ru: set[str], owner: str
) -> str:
    if not owner:
        return ""
    ru_key = type_ru.get(owner.lower(), owner).lower()
    return owner.lower() if ru_key in shared_ru else ru_key


def leading_version(record: dict[str, Any]) -> str | None:
    """`8.3.6` of `8.3.6 (в режиме совместимости с версией 8.3.6 и последующими)`."""
    found = re.match(r"\d+(\.\d+)+", record.get("min_version") or "")
    return found.group() if found else None


def constructor_typed_signature(rec: dict[str, Any]) -> tuple[tuple[str, str, bool], ...]:
    return tuple(
        (
            p["name"].lower(),
            (p.get("param_type") or "").lower(),
            bool(p.get("is_optional")),
        )
        for p in (rec.get("parameters") or [])
    )


def element_key(
    section: str, rec: dict[str, Any], type_ru: dict[str, str], shared_ru: set[str]
) -> tuple[Any, ...]:
    """What tells an element from others: `[:3]` by its Russian name, all of it by both."""
    owner = rec.get("type_name") or ""
    if section == "constructors":
        params = rec.get("parameters") or []
        name: Any = tuple(p["name"].lower() for p in params)
        en: Any = constructor_typed_signature(rec)
    else:
        en = (rec.get("english_name") or "").lower()
        ru = rec["name"].lower()
        name = en if section == "types" and ru in shared_ru else ru
    return section, owner_type_identity(type_ru, shared_ru, owner), name, owner.lower(), en


def carry_older_dates(facts: dict[str, Any], prev: dict[str, Any], oldest: str) -> int:
    """Date the records by `prev` where it knows an earlier version than the archives do.

    An archive only proves that an element is no newer than its release. What the
    `oldest` one already has may date from any release before it, so a record `prev`
    does not date either is left without a version: no date keeps the analyzer silent,
    while a guess would call an element of 8.0 unavailable.
    """
    shared_ru = shared_russian_type_names(prev, facts)

    def keyed(corpus: dict[str, Any]) -> list[tuple[tuple[Any, ...], dict[str, Any]]]:
        type_ru = {t["english_name"].lower(): t["name"] for t in corpus["types"]}
        return [
            (element_key(section, bare_method_name(dict(rec)), type_ru, shared_ru), rec)
            if section == "methods"
            else (element_key(section, rec, type_ru, shared_ru), rec)
            for section in SECTIONS
            for rec in corpus[section]
        ]

    def keep_earlier(
        table: dict[tuple[Any, ...], str | None], k: tuple[Any, ...], version: str | None
    ) -> None:
        if k not in table:
            table[k] = version
        elif version is not None and (
            table[k] is None or version_tuple(version) < version_tuple(table[k])
        ):
            table[k] = version

    prev_items = keyed(prev)
    fact_items = keyed(facts)
    fact_exact = {key[:1] + key[2:] for key, _ in fact_items}

    exact_known: dict[tuple[Any, ...], str | None] = {}
    for key, rec in prev_items:
        keep_earlier(exact_known, key[:1] + key[2:], leading_version(rec))

    fact_unmatched_owner_renamed = {
        (key[0], key[1], key[2], key[4])
        for key, _ in fact_items
        if (key[:1] + key[2:]) not in exact_known
    }
    owner_renamed_known: dict[tuple[Any, ...], str | None] = {}
    short_known: dict[tuple[Any, ...], str] = {}
    unmatched_ctors: dict[
        str, list[tuple[tuple[str, ...], tuple[tuple[str, str, bool], ...], str | None]]
    ] = {}
    for key, rec in prev_items:
        if (key[:1] + key[2:]) in fact_exact:
            continue
        version = leading_version(rec)
        ork = (key[0], key[1], key[2], key[4])
        keep_earlier(owner_renamed_known, ork, version)
        if ork in fact_unmatched_owner_renamed:
            continue
        if key[0] == "constructors":
            unmatched_ctors.setdefault(key[1], []).append((key[2], key[4], version))
        if version is not None:
            short_known[key[:3]] = min(short_known.get(key[:3], version), version, key=version_tuple)

    changed = 0
    for key, rec in fact_items:
        now = rec["min_version"]
        ek = key[:1] + key[2:]
        ork = (key[0], key[1], key[2], key[4])
        if ek in exact_known:
            before = exact_known[ek]
        elif ork in owner_renamed_known:
            before = owner_renamed_known[ork]
        else:
            before = short_known.get(key[:3])
            if before is None and key[0] == "constructors":
                new_params, new_sig = key[2], key[4]
                req = mandatory_count(rec.get("parameters") or [])
                candidates = unmatched_ctors.get(key[1], ())
                typed_prefixes = [
                    ver
                    for old_params, old_sig, ver in candidates
                    if len(old_sig) < len(new_sig)
                    and new_sig[: len(old_sig)] == old_sig
                    and req <= len(old_params)
                ]
                if typed_prefixes:
                    before = min(
                        (v for v in typed_prefixes if v is not None),
                        key=version_tuple,
                        default=None,
                    )
                else:
                    name_prefixes = [
                        ver
                        for old_params, _, ver in candidates
                        if len(old_params) < len(new_params)
                        and new_params[: len(old_params)] == old_params
                        and req <= len(old_params)
                        and ver is not None
                    ]
                    before = min(name_prefixes, key=version_tuple, default=None)
        if before is None:
            before = None if now == oldest else now
        elif now is not None and version_tuple(before) > version_tuple(now):
            before = now
        changed += before != now
        rec["min_version"] = before
    return changed


def carry_newer_records(facts: dict[str, Any], prev: dict[str, Any], latest: str) -> int:
    """Append the records `prev` dates later than `latest`, the newest archive.

    One the archives do have, under either of its names, is left to them (types sharing
    a Russian name stay distinguished by English name). The records go last, so the ids
    of the extracted ones do not depend on them.
    """
    shared_ru = shared_russian_type_names(prev, facts)
    prev_type_ru = {t["english_name"].lower(): t["name"] for t in prev["types"]}

    def cross_keys(section: str, rec: dict[str, Any]) -> set[tuple[Any, ...]]:
        owner = (rec.get("type_name") or "").lower()
        if section == "constructors":
            return set()
        ru_key = (rec.get("name") or "").lower()
        en_key = (rec.get("english_name") or "").lower()
        if section == "types" and ru_key in shared_ru:
            return {("", en_key)} if en_key else set()
        return {(owner, k) for k in (ru_key, en_key) if k}

    def exact_key(section: str, rec: dict[str, Any]) -> tuple[Any, ...]:
        owner = (rec.get("type_name") or "").lower()
        if section == "constructors":
            return (owner, constructor_typed_signature(rec))
        return (owner, (rec.get("name") or "").lower(), (rec.get("english_name") or "").lower())

    carried = 0

    def carry_section(
        section: str,
        resolve_owner: Any = None,
    ) -> None:
        nonlocal carried
        records = facts[section]
        archive_exact = {exact_key(section, rec) for rec in records}
        prev_exact: set[tuple[Any, ...]] = set()
        for prev_rec in prev[section]:
            r = dict(prev_rec)
            if section == "methods":
                r = bare_method_name(r)
            if resolve_owner is not None:
                resolved = resolve_owner(r.get("type_name") or "")
                if resolved is None:
                    continue
                r["type_name"] = resolved
            prev_exact.add(exact_key(section, r))
        # Only archive records absent under their exact key in `prev` can be renames of
        # a `prev` record; a record already present verbatim in `prev` is a distinct sibling.
        archive_renamed_cross = {
            key
            for rec in records
            if exact_key(section, rec) not in prev_exact
            for key in cross_keys(section, rec)
        }
        carried_exact: dict[tuple[Any, ...], int] = {}
        for rec in prev[section]:
            version = rec.get("min_version")
            if not re.fullmatch(r"\d+(\.\d+)*", version or ""):
                continue
            if version_tuple(version) <= version_tuple(latest):
                continue
            rec = dict(rec)
            if section == "methods":
                rec = bare_method_name(rec)
            if resolve_owner is not None:
                resolved = resolve_owner(rec.get("type_name") or "")
                if resolved is None:
                    continue
                rec["type_name"] = resolved
            rec_exact = exact_key(section, rec)
            if rec_exact in archive_exact or (cross_keys(section, rec) & archive_renamed_cross):
                continue
            existing_idx = carried_exact.get(rec_exact)
            if existing_idx is not None:
                existing = records[existing_idx]
                existing["min_version"] = min(existing["min_version"], version, key=version_tuple)
                continue
            if section != "types":
                rec["id"] = len(records)
            carried_exact[rec_exact] = len(records)
            records.append(rec)
            carried += 1

    # Carry types first so newly carried member owners exist in `facts["types"]`.
    carry_section("types")

    facts_owners_exact = {t["english_name"].lower(): t["english_name"] for t in facts["types"]}
    facts_type_ru = {t["english_name"].lower(): t["name"] for t in facts["types"]}
    facts_owner_by_id = {
        owner_type_identity(facts_type_ru, shared_ru, t["english_name"]): t["english_name"]
        for t in facts["types"]
    }

    def resolve_member_owner(owner: str, allow_global_context: bool) -> str | None:
        if allow_global_context and owner == "Global context":
            return owner
        exact = facts_owners_exact.get(owner.lower())
        if exact is not None:
            return exact
        owner_id = owner_type_identity(prev_type_ru, shared_ru, owner)
        return facts_owner_by_id.get(owner_id)

    carry_section("global_functions")
    carry_section("methods", lambda o: resolve_member_owner(o, False))
    carry_section("properties", lambda o: resolve_member_owner(o, True))
    carry_section("constructors", lambda o: resolve_member_owner(o, False))
    return carried


def verify_equivalence(
    facts: dict[str, Any],
    prev_facts_path: Path,
    overlays_path: Path,
    prev_facts: dict[str, Any] | None = None,
) -> None:
    prev = prev_facts if prev_facts is not None else json.loads(prev_facts_path.read_text())
    overlays = json.loads(overlays_path.read_text())

    # 1. Verify all 105 attested member surfaces have 0 missing methods/properties
    edt_types_by_any: dict[str, list[str]] = {}
    for t in facts["types"]:
        edt_types_by_any.setdefault(t["english_name"].lower(), []).append(t["english_name"])
        edt_types_by_any.setdefault(t["name"].lower(), []).append(t["english_name"])
        if ".&lt;" in t["name"]:
            edt_types_by_any.setdefault(t["name"].split(".&lt;")[0].lower(), []).append(t["english_name"])
        if ".<" in t["name"]:
            edt_types_by_any.setdefault(t["name"].split(".<")[0].lower(), []).append(t["english_name"])

    edt_m_by_t: dict[str, set[str]] = {}
    for m in facts["methods"]:
        edt_m_by_t.setdefault(m["type_name"], set()).add(m["english_name"].lower())
    edt_p_by_t: dict[str, set[str]] = {}
    for p in facts["properties"]:
        edt_p_by_t.setdefault(p["type_name"], set()).add(p["english_name"].lower())
    # The attested surface is that of the facts together with the members overlays add.
    for rec in (overlays.get("removed_members") or []) + (
        overlays.get("type_property_additions") or []
    ):
        by_type = edt_m_by_t if rec.get("kind") == "method" else edt_p_by_t
        if "canonical_type" in rec:
            by_type.setdefault(rec["canonical_type"], set()).add(rec["english_name"].lower())

    failures: list[str] = []
    for att in overlays.get("type_member_surface_attestations") or []:
        tn = att["type"]
        cands = edt_types_by_any.get(tn.lower(), [])
        if not cands:
            failures.append(f"attested type missing: {tn}")
            continue
        en = cands[0]
        members = att.get("members") or {}
        miss_m = [x for x in members.get("methods", []) if x.lower() not in edt_m_by_t.get(en, set())]
        miss_p = [x for x in members.get("properties", []) if x.lower() not in edt_p_by_t.get(en, set())]
        if miss_m or miss_p:
            failures.append(f"attested surface drift on {tn} ({en}): miss_m={miss_m}, miss_p={miss_p}")

    # 2. Verify 0 missing constructor types for types present in both corpora (<=8.5.1)
    prev_type_ver = {t["english_name"]: t.get("min_version") for t in prev["types"]}
    edt_type_names = {t["english_name"] for t in facts["types"]}
    prev_ctor_types = {
        c["type_name"]
        for c in prev["constructors"]
        if c["type_name"] in edt_type_names
        and c.get("min_version") not in ("8.5.2", "8.5.3", "8.5.4")
        and prev_type_ver.get(c["type_name"]) not in ("8.5.2", "8.5.3", "8.5.4")
    }
    edt_ctor_types = {c["type_name"] for c in facts["constructors"]}
    miss_ctors = sorted(prev_ctor_types - edt_ctor_types)
    if miss_ctors:
        failures.append(f"missing <=8.5.1 constructor types: {miss_ctors}")

    # 3. Verify that no type, member, global function or constructor became newer
    # than it was: a later date makes the analyzer call an old element unavailable.
    # An element is looked for by both its names, so two members of one Russian
    # name do not hide each other, and types sharing a Russian name stay apart.
    shared_ru = shared_russian_type_names(prev, facts)

    def owner_identity(type_ru: dict[str, str], owner: str) -> str:
        return owner_type_identity(type_ru, shared_ru, owner)

    def dates(
        corpus: dict[str, Any],
        *,
        accept_suffix: bool = False,
    ) -> tuple[
        dict[tuple[Any, ...], str],
        dict[tuple[Any, ...], str],
        dict[tuple[Any, ...], int],
        set[tuple[Any, ...]],
        dict[tuple[Any, ...], int],
    ]:
        type_ru = {t["english_name"].lower(): t["name"] for t in corpus["types"]}
        out: dict[tuple[Any, ...], str] = {}
        titles: dict[tuple[Any, ...], str] = {}
        ctor_mandatory: dict[tuple[Any, ...], int] = {}
        undated: set[tuple[Any, ...]] = set()
        undated_mandatory: dict[tuple[Any, ...], int] = {}
        for section in SECTIONS:
            for rec in corpus[section]:
                norm = bare_method_name(dict(rec)) if section == "methods" else rec
                key = element_key(section, norm, type_ru, shared_ru)
                raw_version = norm.get("min_version")
                if accept_suffix:
                    version = leading_version(norm)
                else:
                    version = (
                        raw_version
                        if raw_version and re.fullmatch(r"\d+(\.\d+)*", raw_version)
                        else None
                    )
                if not version:
                    undated.add(key)
                    if section == "constructors":
                        req = mandatory_count(norm.get("parameters") or [])
                        undated_mandatory[key] = min(undated_mandatory.get(key, req), req)
                    continue
                owner = norm.get("type_name") or ""
                owner_ru = type_ru.get(owner.lower(), owner)
                if section == "constructors":
                    params = norm.get("parameters") or []
                    display = "(" + ", ".join(p["name"] for p in params) + ")"
                    title = f"{owner_ru}{display}" if owner_ru else display
                else:
                    title = f"{owner_ru}.{norm['name']}" if owner_ru else norm["name"]
                if key not in out or version_tuple(version) < version_tuple(out[key]):
                    out[key] = version
                    titles[key] = title
                if section == "constructors":
                    req = mandatory_count(params)
                    ctor_mandatory[key] = min(ctor_mandatory.get(key, req), req)
        return out, titles, ctor_mandatory, undated, undated_mandatory

    now, _, now_mandatory, undated, undated_mandatory = dates(facts)
    previous, prev_titles, _, prev_undated, _ = dates(prev, accept_suffix=True)
    # One that EDT renamed in English is looked for by the Russian name, among the
    # elements the previous facts do not have: a namesake they do have is another one.
    prev_all = set(previous) | prev_undated
    prev_owner_renamed = {(k[0], k[1], k[2], k[4]) for k in prev_all}
    owner_renamed: dict[tuple[Any, ...], str] = {}
    renamed: dict[tuple[Any, ...], str] = {}
    new_ctors: dict[
        str, list[tuple[tuple[str, ...], tuple[tuple[str, str, bool], ...], int, str]]
    ] = {}
    for key, version in now.items():
        if key not in prev_all:
            ork = (key[0], key[1], key[2], key[4])
            owner_renamed[ork] = max(owner_renamed.get(ork, version), version, key=version_tuple)
            if ork not in prev_owner_renamed:
                renamed[key[:3]] = max(
                    renamed.get(key[:3], version), version, key=version_tuple
                )
                if key[0] == "constructors":
                    new_ctors.setdefault(key[1], []).append(
                        (key[2], key[4], now_mandatory[key], version)
                    )
    undated_owner_renamed = {(k[0], k[1], k[2], k[4]) for k in undated if k not in prev_all}
    undated_renamed = {
        k[:3]
        for k in undated
        if k not in prev_all and (k[0], k[1], k[2], k[4]) not in prev_owner_renamed
    }
    undated_new_ctors: dict[
        str, list[tuple[tuple[str, ...], tuple[tuple[str, str, bool], ...], int]]
    ] = {}
    for key in undated:
        if (
            key not in prev_all
            and key[0] == "constructors"
            and (key[0], key[1], key[2], key[4]) not in prev_owner_renamed
        ):
            undated_new_ctors.setdefault(key[1], []).append((key[2], key[4], undated_mandatory[key]))
    for key, before in sorted(previous.items()):
        ork = (key[0], key[1], key[2], key[4])
        after: str | None = None
        lost = False
        if key in now:
            after = now[key]
        elif key in undated:
            lost = True
        elif ork in owner_renamed:
            after = owner_renamed[ork]
        elif ork in undated_owner_renamed:
            lost = True
        elif key[:3] in renamed:
            after = renamed[key[:3]]
        elif key[:3] in undated_renamed:
            lost = True
        elif key[0] == "constructors":
            old_params, old_sig = key[2], key[4]
            typed_dated = [
                version
                for new_params, new_sig, req, version in new_ctors.get(key[1], ())
                if len(old_sig) < len(new_sig)
                and new_sig[: len(old_sig)] == old_sig
                and req <= len(old_params)
            ]
            typed_undated = any(
                len(old_sig) < len(new_sig)
                and new_sig[: len(old_sig)] == old_sig
                and req <= len(old_params)
                for new_params, new_sig, req in undated_new_ctors.get(key[1], ())
            )
            if typed_dated:
                after = max(typed_dated, key=version_tuple)
            elif typed_undated:
                lost = True
            else:
                name_dated = [
                    version
                    for new_params, _, req, version in new_ctors.get(key[1], ())
                    if len(old_params) < len(new_params)
                    and new_params[: len(old_params)] == old_params
                    and req <= len(old_params)
                ]
                if name_dated:
                    after = max(name_dated, key=version_tuple)
                else:
                    lost = any(
                        len(old_params) < len(new_params)
                        and new_params[: len(old_params)] == old_params
                        and req <= len(old_params)
                        for new_params, _, req in undated_new_ctors.get(key[1], ())
                    )
        if after and version_tuple(after) > version_tuple(before):
            failures.append(f"{key[0]}: {prev_titles[key]} moved from {before} to {after}")
        elif lost:
            failures.append(f"{key[0]}: {prev_titles[key]} lost its date {before}")

    # 4. Verify that a constructor of the same canonical signature has not come to demand
    # more arguments (case-insensitive parameter names, matching by exact English owner
    # first and falling back to rename-aware owner identity).
    def fewest_arguments(
        corpus: dict[str, Any],
    ) -> tuple[
        dict[tuple[Any, ...], int],
        dict[tuple[Any, ...], int],
        list[tuple[tuple[Any, ...], tuple[Any, ...], str]],
    ]:
        type_ru = {t["english_name"].lower(): t["name"] for t in corpus["types"]}
        by_en: dict[tuple[Any, ...], int] = {}
        by_id: dict[tuple[Any, ...], int] = {}
        entries: dict[tuple[Any, ...], tuple[tuple[Any, ...], str]] = {}
        for c in corpus["constructors"]:
            params = c.get("parameters") or []
            owner = c.get("type_name") or ""
            params_lc = tuple(p["name"].lower() for p in params)
            en_key = (owner.lower(), params_lc)
            id_key = (owner_identity(type_ru, owner), params_lc)
            req = mandatory_count(params)
            if en_key not in by_en or req < by_en[en_key]:
                by_en[en_key] = req
                entries[en_key] = (id_key, f"{owner}({', '.join(p['name'] for p in params)})")
            by_id[id_key] = min(by_id.get(id_key, req), req)
        ordered = [(en_key, id_key, label) for en_key, (id_key, label) in sorted(entries.items())]
        return by_en, by_id, ordered

    before_by_en, before_by_id, _ = fewest_arguments(prev)
    after_by_en, _, after_entries = fewest_arguments(facts)
    for en_key, id_key, label in after_entries:
        req = after_by_en[en_key]
        before = before_by_en.get(en_key)
        if before is None:
            before = before_by_id.get(id_key, req)
        if req > before:
            failures.append(
                f"constructors: {label} takes at least {req} "
                f"arguments instead of {before}"
            )

    if failures:
        raise SystemExit("Equivalence gate FAILED:\n  - " + "\n  - ".join(failures))
    print(
        f"Equivalence gate PASSED: {len(overlays.get('type_member_surface_attestations') or [])} "
        f"attested surfaces, {len(prev_ctor_types)} <=8.5.1 constructor types and the dates of "
        f"{len(now)} elements verified (0 regressions)."
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--jars-dir", required=True, type=Path)
    parser.add_argument("--canonical-names", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--verify-against", type=Path, default=None)
    parser.add_argument("--overlays", type=Path, default=None)
    args = parser.parse_args()

    jars = sorted(
        (v, p)
        for p in args.jars_dir.glob("*.jar")
        if (v := parse_version(p)) is not None
    )
    if not jars:
        raise SystemExit(f"No com._1c.g5.v8.dt.platform_v*.jar found in {args.jars_dir}")

    canonical_map = json.loads(args.canonical_names.read_text())
    facts = merge_versions(jars, canonical_map)
    if args.verify_against is not None:
        if args.overlays is None:
            raise SystemExit("--verify-against requires --overlays")
        previous = json.loads(args.verify_against.read_text())
        carried = carry_newer_records(facts, previous, version_str(jars[-1][0]))
        print(f"Carried over {carried} records newer than {version_str(jars[-1][0])}")
        dated = carry_older_dates(facts, previous, version_str(jars[0][0]))
        print(f"Dated {dated} records by the previous facts")
        verify_equivalence(facts, args.verify_against, args.overlays, prev_facts=previous)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(facts, ensure_ascii=False, indent=1) + "\n")

    print(
        f"Generated {args.output} from {len(jars)} EDT jars "
        f"({version_str(jars[0][0])}..{version_str(jars[-1][0])}): "
        f"types={len(facts['types'])}, methods={len(facts['methods'])}, "
        f"global_functions={len(facts['global_functions'])}, "
        f"constructors={len(facts['constructors'])}, properties={len(facts['properties'])}"
    )


if __name__ == "__main__":
    main()
