"""Разбор исходников: где код каждого действия и как расширение 1С понимает то, что шлёт сервер.

Это не компилятор: строки и комментарии вырезаются, функции ищутся по тексту. Для карты и подсказки «куда смотреть» этого хватает.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

from .lab import Lab
from .units import READS, UNITS

SRV = "crates/mcp-server/src"
EXT = "extension/src/HTTPServices/BSLAnalyzerService"
SKIP = {"new", "from", "into", "clone", "default", "ok", "err", "map", "get", "len", "iter", "push", "insert", "next", "read", "write", "lock", "parse", "to_string", "is_empty", "as_str", "unwrap_or", "unwrap_or_default", "collect", "filter", "contains", "require", "with", "state", "run", "open", "close", "build", "status", "name", "kind", "path", "line", "text", "format", "extend", "find", "take", "count", "diagnostics", "graph", "trim", "at", "remove", "load", "segment", "single", "single_flight", "current", "failure", "lifecycle", "into_inner", "is_null"}


def strip(t: str) -> str:
    """Строки, символы и комментарии Rust заменены пробелами той же длины."""
    pat = re.compile(r'//[^\n]*|/\*.*?\*/|r(#+)".*?"\1|"(?:\\.|[^"\\])*"|\'(?:\\.[^\']*|[^\'\\])\'', re.S)
    return pat.sub(lambda x: re.sub(r"[^\n]", " ", x[0]), t)


class Code:
    def __init__(self, root: Path):
        self.root = root
        self.text: dict[str, str] = {}
        self.bare: dict[str, str] = {}
        self.rows: dict[str, list[str]] = {}
        self.fns: dict[str, list[dict]] = {}
        for p in sorted((root / SRV).rglob("*.rs")):
            rel = p.relative_to(root).as_posix()
            if "test" in p.stem or "/tests/" in rel:
                continue
            t = p.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n")
            self.text[rel], self.bare[rel] = t, strip(t)
            for x in list(re.finditer(r"(?m)^#\[cfg\(test\)\]\s*\n(?:#\[[^\n]*\n)*(?:pub(?:\([^)]*\))? )?mod \w+ (?=\{)", self.bare[rel])):
                b = self.close(rel, x.end())
                blank = re.sub(r"[^\n]", " ", self.bare[rel][x.start():b])
                self.bare[rel] = self.bare[rel][: x.start()] + blank + self.bare[rel][b:]
            for x in re.finditer(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))? )?(?:async )?(?:const )?fn (\w+)", self.bare[rel]):
                a = self.bare[rel].find("{", x.end())
                semi = self.bare[rel].find(";", x.end())
                if a < 0 or 0 <= semi < a:
                    continue
                b = self.close(rel, a)
                self.fns.setdefault(x[1], []).append({"name": x[1], "file": rel, "line": self.line(rel, x.start(1)), "end": self.line(rel, b), "a": a, "b": b})

    def close(self, rel: str, a: int) -> int:
        d = 0
        for x in re.compile("[{}]").finditer(self.bare[rel], a):
            d += 1 if x[0] == "{" else -1
            if not d:
                return x.start()
        return len(self.bare[rel])

    def line(self, rel: str, at: int) -> int:
        return self.text[rel].count("\n", 0, at) + 1

    def body(self, f: dict) -> list[str]:
        """Строки функции без комментариев."""
        rel = f["file"]
        if rel not in self.rows:
            self.rows[rel] = self.bare[rel].split("\n")
        return self.rows[rel][f["line"] - 1:f["end"]]

    def entry(self, tool: str) -> dict | None:
        """Обработчик инструмента: функция сразу после #[tool(name = "…")]."""
        for rel, t in self.text.items():
            x = re.search(r'#\[tool\(\s*name = "' + tool + r'"', t)
            if x:
                f = re.search(r"async fn (\w+)", self.bare[rel][x.end():])
                return next((d for d in self.fns.get(f[1], []) if d["file"] == rel), None) if f else None
        return None

    def arms(self, f: dict, action: str) -> list[tuple[int, int]]:
        """Куски обработчика, которые относятся к действию: ветви match и сравнения с ним."""
        rel, t, out = f["file"], self.text[f["file"]], []
        camel = "".join(w.capitalize() for w in action.split("_"))
        for x in re.finditer(rf'"{action}"(?:\s*\|\s*"\w+")*\)?(?:\s+if [^=]+)?\s*=>|(?:"\w+"\s*\|\s*)+"{action}"[^=]*=>|SearchCommand::{camel}\b[^=\n]*(?:\{{[^}}]*\}}\s*)?=>|action == "{action}"', t[f["a"]:f["b"]]):
            a = f["a"] + x.end()
            brace = self.bare[rel].find("{", a)
            stop = self.bare[rel].find("\n", a)
            if 0 <= brace < stop:
                out.append((a, self.close(rel, brace)))
            else:
                out.append((a, self.bare[rel].find(",\n", a)))
        return out

    def called(self, rel: str, a: int, b: int) -> list[dict]:
        """Функции сервера, которые вызывает кусок кода, в порядке появления."""
        out, seen = [], set()
        for x in re.finditer(r"((?:\w+::)*)(\w+)(?:::<[^>]*>)?\s*\(", self.bare[rel][a:b]):
            name = x[2]
            if name in seen or name in SKIP or name not in self.fns:
                continue
            seen.add(name)
            hint = [w for w in x[1].split("::") if w and w not in ("tools", "crate", "self", "super", "Self")]
            ds = self.fns[name]
            pick = [d for d in ds if hint and hint[-1].lower() in d["file"].lower()] or ([d for d in ds if d["file"] == rel] if not hint else []) or (ds if len(ds) == 1 else [])
            if pick:
                out.append(pick[0])
        return out


def chain(code: Code, f: dict, spans: list[tuple[int, int]]) -> list[dict]:
    out = [{"name": f["name"], "file": f["file"], "line": f["line"], "end": f["end"], "depth": 0}]
    seen = {(f["file"], f["line"])}

    def walk(rel: str, a: int, b: int, depth: int) -> None:
        for d in code.called(rel, a, b)[: 8 if depth == 1 else 5]:
            if (d["file"], d["line"]) in seen or len(out) >= 16:
                continue
            seen.add((d["file"], d["line"]))
            out.append({"name": d["name"], "file": d["file"], "line": d["line"], "end": d["end"], "depth": depth})
            if depth < 3:
                walk(d["file"], d["a"], d["b"], depth + 1)
    for a, b in spans or [(f["a"], f["b"])]:
        walk(f["file"], a, b, 1)
    return out


def run(lab: Lab, root: Path) -> dict[str, Any]:
    code = Code(root)
    tests = "\n".join(p.read_text(encoding="utf-8", errors="replace") for d in ("tests", "src") for p in (root / "crates/mcp-server" / d).rglob("*.rs") if d == "tests" or "test" in p.stem)
    docs = {p.relative_to(root).as_posix(): p.read_text(encoding="utf-8", errors="replace") for p in (root / "docs/mcp").glob("*.md")}
    out: dict[str, Any] = {"tools": {}, "tables": {}}
    for unit in lab.schema:
        tool, action = UNITS.get(unit, (unit, None))
        f = code.entry(tool)
        if not f:
            continue
        spans: list[tuple[int, int]] = []
        if action:
            spans = code.arms(f, action)
            for d in code.called(f["file"], f["a"], f["b"]):
                if not spans and ("dispatch" in d["name"] or d["name"].startswith(tool)):
                    spans, f = code.arms(d, action), d
        links = chain(code, f, spans)
        params = {}
        for p in lab.params(unit):
            at = next(((c["file"], n) for c in links for n, row in enumerate(code.body(c), c["line"]) if re.search(rf"\b{p}\b", row)), None)
            params[p] = {"at": f"{at[0]}:{at[1]}" if at else None, "read": bool(at), "declared": None}
        first = links[1] if len(links) > 1 else links[0]
        out["tools"][unit] = {"origin": "mcp-server", "handler": {"file": first["file"], "line": first["line"]}, "chain": links, "tables": {t: {"at": f"{links[-1]['file']}:{links[-1]['line']}"} for t in READS.get(unit, [])},
                              "params": params, "tests": len(re.findall(rf'"{action or tool}"', tests)), "ext_tests": 0, "docs": sorted(Path(n).name for n, t in docs.items() if (f"action={action}" in t or f'"action":"{action}"' in t or f"`{action}`" in t if action else f"`{tool}`" in t))[:6]}
    contract(lab, root)
    flags(lab, docs)
    return out


# ─────────────────────────── расширение 1С ───────────────────────────────────

HANDLER = {"/query": "ЗапросPOST", "/validate-query": "ПроверкаЗапросаPOST", "/check-syntax": "ПроверкаСинтаксисаPOST", "/execute": "ВыполнитьPOST", "/eval": "ВычислитьPOST", "/event-log": "ЖурналРегистрацииPOST",
           "/metadata-list": "СписокМетаданныхPOST", "/metadata-structure": "СтруктураМетаданныхPOST"}
RESULT = {"/query": "QueryResult", "/validate-query": "ValidateQueryResult", "/check-syntax": "CheckSyntaxResult", "/execute": "ExecuteResult", "/eval": "EvalResult", "/event-log": "EventLogResult", "/metadata-list": "MetadataListResult", "/metadata-structure": "MetadataStructureResult"}
UNIT_OF = {"/query": "query execute", "/validate-query": "query validate", "/check-syntax": "execute check", "/execute": "execute run", "/eval": "execute eval", "/event-log": "event_log", "/metadata-list": "metadata tree", "/metadata-structure": "metadata object"}


def facts(root: Path) -> dict[str, bool]:
    """Что делает расширение с полученными значениями. Нужны до живых проверок."""
    mod = root / EXT / "Ext/Module.bsl"
    if not mod.is_file():
        return {}
    text = mod.read_text(encoding="utf-8-sig").replace("\r", "")
    q, log = body(text, "ЗапросPOST"), body(text, "ПостроитьОтборЖурнала")
    return {"ext.query_gate": bool(re.search(r"Лев\(\s*ТекстЗапроса", q)), "ext.query_dates": bool(re.search(r"XMLЗначение|ПрочитатьДатуJSON|ДатаИзISO|ИменаСвойствСоЗначениямиДата", q)), "ext.log_end_of_day": "КонецДня" in log}


def body(text: str, name: str) -> str:
    x = re.search(rf"(?ms)^(?:Функция|Процедура) {name}\(.*?^Конец(?:Функции|Процедуры)", text)
    return x[0] if x else ""


def contract(lab: Lab, root: Path) -> None:
    mod, client = root / EXT / "Ext/Module.bsl", root / "crates/onec-client/src/lib.rs"
    if not mod.is_file() or not client.is_file():
        return
    text = mod.read_text(encoding="utf-8-sig").replace("\r", "")
    xml = (root / (EXT + ".xml")).read_text(encoding="utf-8-sig")
    rust = client.read_text(encoding="utf-8")
    routes = {re.search(r"<Template>([^<]+)</Template>", b)[1]: re.findall(r"<Handler>(\w+)</Handler>", b) for b in re.split(r"<URLTemplate ", xml)[1:] if "<Template>" in b}
    where = lambda needle: f"{EXT}/Ext/Module.bsl:{text[: text.index(needle)].count(chr(10)) + 1}" if needle in text else f"{EXT}/Ext/Module.bsl:1"  # noqa: E731
    for path in sorted(set(re.findall(r'self\.post\(\s*"(/[\w-]+)"', rust)) | set(HANDLER)):
        h = routes.get(path, [])
        unit = UNIT_OF.get(path)
        kw: dict[str, Any] = {"tool": unit, "area": "source", "cause": "live-contract"}
        lab.add(f"contract.route{path.replace('/', '.')}", f"{path}: адрес есть в расширении", bool(h) and all(body(text, n) for n in h), sev="crit", expected="шаблон адреса и обработчик", actual=f"обработчики: {h}", **kw)
        st = re.search(rf"(?s)pub struct {RESULT.get(path, 'НЕТ')} \{{(.*?)\n\}}", rust)
        if st and h:
            code = body(text, h[0])
            need = [n or f for attrs, n, f, ty in re.findall(r'((?:\s*(?:///[^\n]*|#\[[^\]]*\])\n)*)(?:\s*#\[serde\(rename = "([^"]+)"[^\n]*\n)?\s*pub (\w+): ([^\n]+),', st[1]) if "default" not in attrs and not ty.startswith("Option")]
            miss = [n for n in need if f'"{n}"' not in code]
            lab.add(f"contract.fields{path.replace('/', '.')}", f"{path}: расширение отдаёт все обязательные поля", not miss, expected=", ".join(need) or "обязательных полей нет", actual="нет: " + ", ".join(miss), at=where(f"Функция {h[0]}("), **kw)
    err = body(text, "ОтветОшибка")
    lab.add("contract.error_json", "Текст ошибки экранируется", "СформироватьJSON" in err or "СтрЗаменить" in err, tool="query execute", area="source", sev="minor", cause="error-json", expected="JSON собран через ЗаписатьJSON", actual="Текст вставлен между кавычками как есть: кавычка или перевод строки в описании ошибки дают неверный JSON.", at=where("Функция ОтветОшибка("))


def flags(lab: Lab, docs: dict[str, str]) -> None:
    """Ключи из примеров документации обязаны существовать."""
    spec = lab.cli_contract
    if not spec.get("cli"):
        return
    names: set[str] = set()

    def walk(c: dict) -> None:
        for a in c.get("args", []):
            names.update([a["name"], *a.get("aliases", [])])
        for s in c.get("commands", []):
            walk(s)
    walk(spec["cli"])
    bad: dict[str, set[str]] = {}
    for n, t in docs.items():
        for block in re.findall(r"```(?:bash|powershell|sh)\n(.*?)```", t, re.S):
            for cmd in re.findall(r"(?m)^\s*(?:\w+=\S+ )*bsl-analyzer (?:[^\n]*\\\n)*[^\n]*", block):
                for f in re.findall(r"(?<=\s)--([a-zA-Z][\w-]*)", cmd):
                    if f not in names | {"version", "help"} and not f.startswith("launcher-"):
                        bad.setdefault(Path(n).name, set()).add(f)
    lab.add("docs.flags", "Ключи из документации есть у программы", not bad, area="source", sev="minor", cause="doc-wrong", expected="все ключи из примеров docs/mcp", actual=json.dumps({k: sorted(v) for k, v in bad.items()}, ensure_ascii=False))
