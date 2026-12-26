"""Единица проверки — действие инструмента: «graph callers», «metadata object». Здесь схема раскладывается по действиям."""

from __future__ import annotations

import re

ACTIONS = {
    "search": ["search_code", "find_docs", "search_docs", "list_platform", "status"], "graph": ["overview", "node", "source", "neighbors", "callers", "callees", "resolve", "schema", "status"],
    "metadata": ["info", "tree", "object", "form", "template", "status"], "diagnostics": ["file", "snippet", "workspace", "catalog", "schema", "status"],
    "query": ["validate", "execute", "schema"], "execute": ["check", "run", "eval"],
    "debug": ["attach", "disconnect", "set_breakpoint", "remove_breakpoint", "continue", "step", "wait_stop", "stack_trace", "locals", "eval"],
}
SINGLE = ["symbol_info", "outline", "references", "syntax_help", "event_log", "its_help"]
UNITS: dict[str, tuple[str, str | None]] = {f"{t} {a}": (t, a) for t, acts in ACTIONS.items() if t != "debug" for a in acts} | {t: (t, None) for t in [*SINGLE, "debug"]}

GROUPS = {
    "Поиск и символы": ["search search_code", "symbol_info", "references", "outline"],
    "Граф вызовов": [f"graph {a}" for a in ACTIONS["graph"]],
    "Метаданные": [f"metadata {a}" for a in ACTIONS["metadata"]],
    "Диагностики": [f"diagnostics {a}" for a in ACTIONS["diagnostics"]],
    "Справка платформы": ["syntax_help", "search list_platform", "search find_docs", "search search_docs", "search status", "its_help"],
    "Запуск": ["cli contract", "cli analyze", "cli check-config", "cli rules", "http", "lsp"],
    "Запросы и живая 1С": ["query validate", "query execute", "query schema", "execute check", "execute run", "execute eval", "event_log", "debug"],
}
X, G, D, R, L = "Метаданные XML", "Граф bsl-graph.db", "Каталог платформы", "Модули BSL", "Поиск bsl-search.db"
READS: dict[str, list[str]] = {
    "search search_code": [L, "Расширения"], "search status": [L], "search find_docs": [D], "search search_docs": [D], "search list_platform": [D], "syntax_help": [D], "its_help": [],
    "symbol_info": [R, X, G, D, "Расширения"], "references": [R, X, "Формы и макеты", "Расширения"], "outline": [R],
    **{f"graph {a}": [G, "Расширения"] for a in ("overview", "neighbors", "callers", "callees")}, "graph node": [G], "graph source": [G, R], "graph resolve": [G, R, X, D], "graph schema": [], "graph status": [G],
    "metadata info": [X], "metadata tree": [X, "Расширения", "1С: metadata"], "metadata object": [X, "Формы и макеты", "Расширения", "1С: metadata"], "metadata form": ["Формы и макеты", "Расширения"], "metadata template": ["Формы и макеты"], "metadata status": [X],
    "diagnostics file": [R, X, "Правила диагностики", "bsl-analyzer.toml"], "diagnostics snippet": [R, X, "Правила диагностики", "bsl-analyzer.toml"], "diagnostics workspace": [R, X, "Правила диагностики", "bsl-analyzer.toml"],
    "diagnostics catalog": ["Правила диагностики"], "diagnostics schema": [], "diagnostics status": [R],
    "query validate": [X, "1С: validate-query"], "query execute": ["1С: query"], "query schema": [], "execute check": ["1С: check-syntax"], "execute run": ["1С: execute"], "execute eval": ["1С: eval"], "event_log": ["1С: event-log"], "debug": [],
}
# Параметры, у которых в описании не сказано, к какому действию они относятся, либо сказано неполно.
APPLIES: dict[str, dict[str, list[str]]] = {
    "metadata": {"connection": ["tree", "object"], "mode": ["info", "tree", "object", "form", "template"], "object_type": ["object", "form", "template"], "object_name": ["object", "form", "template"], "root_id": ["form", "template", "object"],
                 "max_output_tokens": ["info", "tree", "object", "form", "template"], "filter": ["tree"], "max_items": ["tree"], "meta_type": ["tree"], "name_mask": ["tree"], "form_name": ["form"], "template_name": ["template"], "predefined_code": ["object"]},
    "graph": {"call_sites": ["neighbors", "callers", "callees"], "max_call_sites": ["neighbors", "callers", "callees"], "depth": ["neighbors"], "dir": ["neighbors"], "detail": ["node", "neighbors", "callers", "callees"],
              "edge_kinds": ["neighbors", "callers", "callees"], "provenance": ["neighbors", "callers", "callees"], "id": ["node", "neighbors", "callers", "callees"], "ids": ["source"], "max_nodes": ["neighbors", "callers", "callees"],
              "max_output_tokens": ["source", "node", "neighbors", "callers", "callees"], "query": ["resolve"], "top": ["overview", "resolve"]},
    "query": {"connection": ["validate", "execute"], "query": ["validate", "execute"], "limit": ["execute"], "parameters": ["execute"], "max_output_tokens": ["validate", "execute"], "root_id": ["validate"]},
    "execute": {"connection": ["check", "run", "eval"], "code": ["check", "run", "eval"], "max_output_tokens": ["check", "run", "eval"], "context": ["check"], "input_kind": ["check"], "module_type": ["check"]},
    "diagnostics": {"path": ["file", "snippet"], "root_id": ["file", "snippet"], "codes": ["catalog", "file", "snippet"], "max_output_tokens": ["catalog", "file", "snippet", "workspace"], "range_start": ["file"], "range_end": ["file"],
                    "detail": ["file", "snippet"], "max_findings": ["file", "snippet"], "min_severity": ["file", "snippet"], "locale": ["catalog"], "max_files": ["workspace"], **{p: ["snippet"] for p in ("code", "code_kind", "environment", "known_variables")}},
}
REQUIRED = {"metadata object": ["object_type", "object_name"], "metadata form": ["object_type"], "metadata template": ["object_type"], "graph node": ["id"], "graph neighbors": ["id"], "graph callers": ["id"], "graph callees": ["id"],
            "graph source": ["ids"], "graph resolve": ["query"], "diagnostics file": ["path"], "diagnostics snippet": ["code"], "query validate": ["query"], "query execute": ["query"]}


def variants(schema: dict) -> list[dict]:
    """Варианты oneOf с подставленными $ref; если вариантов нет — сама схема."""
    defs = schema.get("$defs", {})

    def full(s: dict) -> dict:
        base = defs.get(s["$ref"].rsplit("/", 1)[-1], {}) if "$ref" in s else {}
        return {"properties": {k: v for k, v in {**base.get("properties", {}), **s.get("properties", {})}.items() if v is not False}, "required": sorted({*base.get("required", []), *s.get("required", [])})}
    return [full(s) for s in schema.get("oneOf", [])] or [{"properties": schema.get("properties", {}), "required": schema.get("required", [])}]


def plain(s: dict, defs: dict, deep: int = 6) -> dict:
    """Описание параметра без ссылок. Перечисление Rust записано как anyOf из $ref и null, а значения с описаниями - как oneOf из const."""
    if not isinstance(s, dict) or not deep:
        return s if isinstance(s, dict) else {}
    if "$ref" in s:
        return plain({**defs.get(s["$ref"].rsplit("/", 1)[-1], {}), **{k: v for k, v in s.items() if k != "$ref"}}, defs, deep - 1)
    if "items" in s:
        s = {**s, "items": plain(s["items"], defs, deep - 1)}
    if "allOf" in s:
        subs = [plain(sub, defs, deep - 1) for sub in s["allOf"]]
        rest = {k: v for k, v in s.items() if k != "allOf"}
        merged = {k: v for sub in (*subs, rest) for k, v in sub.items() if k not in ("enum", "const")}
        sets = [[sub["const"]] if "const" in sub else sub["enum"] for sub in (*subs, rest) if "const" in sub or "enum" in sub]
        if sets:
            merged["enum"] = [v for v in sets[0] if all(v in other for other in sets[1:])]
        return plain(merged, defs, deep - 1)
    key = next((k for k in ("anyOf", "oneOf") if s.get(k)), None)
    some = [x for x in (plain(x, defs, deep - 1) for x in s.get(key, [])) if x.get("type") != "null"] if key else []
    if some and all("const" in x or "enum" in x for x in some):
        some = [{"type": some[0].get("type") or "string", "enum": [v for x in some for v in (x["enum"] if "enum" in x else [x["const"]])]}]
    return {**some[0], **{k: v for k, v in s.items() if k != key}} if len(some) == 1 else s


def params_of(tool: dict) -> dict[str, dict]:
    """{единица: {"description", "params", "required"}} для одного инструмента из tools/list."""
    name, text = tool["name"], tool.get("description") or ""
    vs = [{**v, "properties": {p: plain(d, tool["inputSchema"].get("$defs", {})) for p, d in v["properties"].items()}} for v in variants(tool["inputSchema"])]
    if name not in ACTIONS or name == "debug":
        params = {k: v for s in vs for k, v in s["properties"].items()}
        req = [k for k in params if all(k in s["required"] for s in vs)]
        return {name: {"description": text, "params": params, "required": req}}
    out = {}
    for act in dict.fromkeys(actions_in(tool, vs)):
        own = next((s for s in vs if act == s["properties"].get("action", {}).get("const") or s["properties"].get("action", {}).get("enum") == [act] or (len(vs) > 1 and act in (s["properties"].get("action", {}).get("enum") or ()))), None)
        s = own or vs[0]
        params = {}
        for p, d in s["properties"].items():
            if p == "action":
                continue
            if own or act in APPLIES.get(name, {}).get(p, named(d.get("description") or "", ACTIONS[name]) or ACTIONS[name]):
                params[p] = d
        unit = f"{name} {act}"
        UNITS.setdefault(unit, (name, act))
        out[unit] = {"description": text, "params": params, "required": [p for p in s["required"] if p in params] if own else [p for p in params if p in s["required"] or p in REQUIRED.get(unit, [])]}
    return out


def named(text: str, actions: list[str]) -> list[str]:
    """Действия, названные в начале описания параметра: «`file`/`snippet`: …»."""
    m = re.match(r"((?:`\w+`[/, ]*)+):", text)
    return [a for a in re.findall(r"`(\w+)`", m[1]) if a in actions] if m else []


def actions_in(tool: dict, vs: list[dict] | None = None) -> list[str]:
    """Действия из схемы параметра action (oneOf/const, enum или описание): так видны и новые, и удалённые."""
    defs = tool["inputSchema"].get("$defs", {})
    if vs is None:
        vs = [{**v, "properties": {p: plain(d, defs) for p, d in v["properties"].items()}} for v in variants(tool["inputSchema"])]
    explicit: list[str] = []
    acts = [s["properties"]["action"] for s in vs if isinstance(s["properties"].get("action"), dict)]
    if not acts:
        return []
    for act in acts:
        if isinstance(act.get("const"), str):
            explicit.append(act["const"])
        elif act.get("enum"):
            explicit.extend(v for v in act["enum"] if isinstance(v, str))
    if explicit:
        return explicit
    if any("const" in act or "enum" in act or not (act.get("type") in (None, "string") or isinstance(act.get("type"), list) and "string" in act["type"]) for act in acts):
        return []
    desc = next((act.get("description") or "" for act in acts if act.get("description")), "")
    first = re.sub(r"\([^)]*\)", "", desc.split(".")[0])
    found = [m[-1] for part in first.split("|") if (m := re.findall(r"\b[a-z][a-z0-9_]{2,}\b", part))] if "|" in first else re.findall(r"\b[a-z][a-z0-9_]{2,}\b", first)
    pat = next((a["pattern"] for a in acts if isinstance(a.get("pattern"), str)), None)
    banned = {v for a in acts if isinstance(a.get("not"), dict) for v in (([a["not"]["const"]] if "const" in a["not"] else []) + list(a["not"].get("enum") or ()))}
    return [x for x in found if x not in banned and (not pat or re.search(pat, x))]
