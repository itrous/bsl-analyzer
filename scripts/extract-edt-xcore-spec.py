#!/usr/bin/env python3
"""Extract prose-free structural schema facts (classes, fields, EMF defaults) from 1C:EDT .xcore models.

Reads either an extracted schemas directory (`--schemas-dir`) or a 1C:EDT `.car` archive
(`--edt-car`) and emits a clean JSON specification containing namespaces, enum literals
(with EMF default literal 0), class hierarchies, fields, and effective EMF default values.
No 1C comments or descriptive prose are ever retained.
"""

from __future__ import annotations

import argparse
import io
import json
import re
import sys
import zipfile
from pathlib import Path
from typing import Any

TARGET_JARS = (
    "com._1c.g5.v8.dt.metadata_",
    "com._1c.g5.v8.dt.metadata.extension_",
    "com._1c.g5.v8.dt.form.model_",
    "com._1c.g5.v8.dt.mcore_",
    "com._1c.g5.v8.dt.rights.model_",
    "com.e1c.g5.v8.dt.distribution.model_",
    "com._1c.g5.v8.dt.cmi.model_",
)

NS_RE = re.compile(r'@Ecore\([^)]*nsPrefix\s*=\s*"([^"]*)"[^)]*nsURI\s*=\s*"([^"]*)"')
NS_REV_RE = re.compile(r'@Ecore\([^)]*nsURI\s*=\s*"([^"]*)"[^)]*nsPrefix\s*=\s*"([^"]*)"')
ENUM_START_RE = re.compile(r"^\s*enum\s+(\w+)\s*(?:\{(.*))?$")
CLASS_START_RE = re.compile(
    r"^\s*(?:abstract\s+)?(?:class|interface)\s+(\w+)(?:\s+extends\s+([^{]+))?(?:\s+wraps\s+([^{]+))?\s*(?:\{(.*))?$"
)
ENUM_LITERAL_RE = re.compile(r'^\s*(\^?\w+)(?:\s+as\s+"([^"]+)")?(?:\s*=\s*(-?\d+))?\s*,?\s*$')
FIELD_RE = re.compile(
    r"^\s*(?P<mods>(?:(?:contains|refers|transient|derived|readonly|volatile|unsettable|id|local|unordered|unique|resolving)\s+)*)"
    r"(?P<type>[A-Za-z_][\w.<>,\s]*?)(?P<card>\[\s*(?:\d+(?:\.\.(?:\d+|\*))?|\*|\+)?\s*\])?\s+"
    r"(?P<name>\^?\w+)(?:\s*=\s*(?P<default>\"[^\"]*\"|-?\d+|true|false))?(?:\s+opposite\s+\w+)?\s*;?\s*$"
)


TOKEN_RE = re.compile(r'"(?:\\.|[^"\\])*"|/\*.*?\*/|//[^\n]*', flags=re.S)


def strip_comments(text: str) -> str:
    return TOKEN_RE.sub(lambda m: m.group(0) if m.group(0).startswith('"') else "", text)


def strip_string_literals(line: str) -> str:
    return re.sub(r'"(?:\\.|[^"\\])*"', '""', line)


def extract_block(lines: list[str], start_idx: int) -> tuple[list[str], int]:
    """Return the body lines strictly inside the outermost `{ ... }` block and its ending line index."""
    depth = 0
    seen_open = False
    body: list[str] = []
    for idx in range(start_idx, len(lines)):
        line = lines[idx]
        buf: list[str] = []
        in_str = False
        esc = False
        closed = False
        for ch in line:
            if in_str:
                if seen_open and depth >= 1:
                    buf.append(ch)
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
                continue
            if ch == '"':
                in_str = True
                if seen_open and depth >= 1:
                    buf.append(ch)
            elif ch == "{":
                if seen_open and depth >= 1:
                    buf.append(ch)
                depth += 1
                seen_open = True
            elif ch == "}":
                depth -= 1
                if seen_open and depth == 0:
                    closed = True
                    break
                if seen_open and depth >= 1:
                    buf.append(ch)
            elif seen_open and depth >= 1:
                buf.append(ch)
        chunk = "".join(buf).strip()
        if chunk:
            body.append(chunk)
        if closed:
            return body, idx
    return body, len(lines) - 1


def split_top_level(text: str, sep: str) -> list[str]:
    parts: list[str] = []
    buf: list[str] = []
    in_str = False
    esc = False
    for ch in text:
        if in_str:
            buf.append(ch)
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
            buf.append(ch)
        elif ch == sep:
            item = "".join(buf).strip()
            if item:
                parts.append(item)
            buf = []
        else:
            buf.append(ch)
    tail = "".join(buf).strip()
    if tail:
        parts.append(tail)
    return parts


def find_block_end(lines: list[str], start_idx: int) -> int:
    _, end = extract_block(lines, start_idx)
    return end


def parse_xcore(source_name: str, raw: str) -> dict[str, Any]:
    clean = strip_comments(raw)
    ns_prefix, ns_uri = "", ""
    m = NS_RE.search(clean)
    if m:
        ns_prefix, ns_uri = m.group(1), m.group(2)
    else:
        m = NS_REV_RE.search(clean)
        if m:
            ns_uri, ns_prefix = m.group(1), m.group(2)

    lines = clean.splitlines()
    enums: dict[str, dict[str, Any]] = {}
    classes: dict[str, dict[str, Any]] = {}

    i = 0
    while i < len(lines):
        line = lines[i].strip()
        em = ENUM_START_RE.match(line)
        if em:
            name = em.group(1)
            body_lines, end = extract_block(lines, i)
            literals: list[dict[str, Any]] = []
            next_code = 0
            for body_line in body_lines:
                for piece in split_top_level(body_line, ","):
                    s = piece.strip()
                    if not s or s.startswith("@"):
                        continue
                    lm = ENUM_LITERAL_RE.match(s)
                    if not lm:
                        continue
                    lit_name = lm.group(1).lstrip("^")
                    wire = lm.group(2) or lit_name
                    code = int(lm.group(3)) if lm.group(3) is not None else next_code
                    next_code = code + 1
                    literals.append({"name": lit_name, "wire": wire, "code": code})
            default_lit = next((x["wire"] for x in literals if x["code"] == 0), None)
            if default_lit is None and literals:
                default_lit = literals[0]["wire"]
            enums[name] = {
                "source": source_name,
                "default": default_lit,
                "literals": literals,
            }
            i = end + 1
            continue

        cm = CLASS_START_RE.match(line)
        if cm:
            name = cm.group(1)
            extends_raw = cm.group(2) or ""
            extends = [p.strip() for p in extends_raw.split(",") if p.strip()]
            body_lines, end = extract_block(lines, i)
            fields: list[dict[str, Any]] = []
            body_idx = 0
            while body_idx < len(body_lines):
                s = body_lines[body_idx].strip()
                if not s or s.startswith("@"):
                    body_idx += 1
                    continue
                s_no_str = strip_string_literals(s)
                if s.startswith("op ") or "{" in s_no_str:
                    body_idx = (
                        find_block_end(body_lines, body_idx) + 1
                        if "{" in s_no_str
                        else body_idx + 1
                    )
                    continue
                for stmt in split_top_level(s, ";"):
                    fm = FIELD_RE.match(stmt)
                    if fm:
                        mods = set(fm.group("mods").split())
                        ftype = fm.group("type").strip()
                        card = fm.group("card") or ""
                        many = bool(card and card.strip("[]") not in ("1", "0..1"))
                        fname = fm.group("name").lstrip("^")
                        raw_def = fm.group("default")
                        explicit_def = raw_def.strip('"') if raw_def is not None else None
                        fields.append(
                            {
                                "name": fname,
                                "type": ftype,
                                "many": many,
                                "containment": "contains" in mods,
                                "transient": "transient" in mods or "derived" in mods,
                                "explicit_default": explicit_def,
                            }
                        )
                body_idx += 1
            classes[name] = {
                "source": source_name,
                "extends": extends,
                "fields": fields,
            }
            i = end + 1
            continue

        i += 1

    return {
        "ns_prefix": ns_prefix,
        "ns_uri": ns_uri,
        "enums": enums,
        "classes": classes,
    }


def resolve_effective_default(
    field: dict[str, Any],
    pkg_key: str,
    enums: dict[str, dict[str, Any]],
    short_enums: dict[str, list[str]],
) -> Any:
    if field["many"]:
        return []
    if field["explicit_default"] is not None:
        return field["explicit_default"]
    ftype = field["type"]
    if ftype in ("boolean", "EBoolean"):
        return "false"
    if ftype in ("int", "long", "short", "EInt", "ELong"):
        return "0"
    local_key = f"{pkg_key}:{ftype}" if pkg_key else ftype
    if local_key in enums:
        return enums[local_key]["default"]
    if ftype in enums:
        return enums[ftype]["default"]
    candidates = short_enums.get(ftype, [])
    if len(candidates) == 1:
        return enums[candidates[0]]["default"]
    return None


def load_sources_from_dir(root: Path) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    for path in sorted(root.rglob("*.xcore")):
        rel = path.relative_to(root).as_posix()
        out.append((rel, path.read_text(encoding="utf-8")))
    return out


def load_sources_from_car(car_path: Path) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    with zipfile.ZipFile(car_path) as car:
        for name in sorted(car.namelist()):
            if not name.endswith(".jar"):
                continue
            base = name.rsplit("/", 1)[-1]
            if not any(base.startswith(p) for p in TARGET_JARS):
                continue
            with zipfile.ZipFile(io.BytesIO(car.read(name))) as jar:
                for entry in sorted(jar.namelist()):
                    if entry.endswith(".xcore"):
                        out.append((f"{base}:{entry}", jar.read(entry).decode("utf-8")))
    return out


def build_spec(sources: list[tuple[str, str]]) -> dict[str, Any]:
    namespaces: dict[str, str] = {}
    enums: dict[str, dict[str, Any]] = {}
    classes: dict[str, dict[str, Any]] = {}
    short_enums: dict[str, list[str]] = {}

    for source_name, raw in sorted(sources, key=lambda item: item[0]):
        parsed = parse_xcore(source_name, raw)
        pkg_key = parsed["ns_prefix"] or source_name
        if parsed["ns_uri"]:
            namespaces[parsed["ns_uri"]] = parsed["ns_prefix"]
        for ename, edata in parsed["enums"].items():
            qname = f"{pkg_key}:{ename}"
            edata["package"] = pkg_key
            edata["short_name"] = ename
            enums[qname] = edata
            short_enums.setdefault(ename, []).append(qname)
        for cname, cdata in parsed["classes"].items():
            qname = f"{pkg_key}:{cname}"
            cdata["package"] = pkg_key
            cdata["short_name"] = cname
            classes[qname] = cdata

    for cls in classes.values():
        pkg_key = cls["package"]
        for field in cls["fields"]:
            field["effective_default"] = resolve_effective_default(
                field, pkg_key, enums, short_enums
            )

    return {
        "schema_version": 2,
        "namespaces": dict(sorted(namespaces.items())),
        "enums": dict(sorted(enums.items())),
        "classes": dict(sorted(classes.items())),
    }


def self_check(spec: dict[str, Any]) -> None:
    def check(cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"self-check failed: {msg}")

    def field_default(cls_key: str, field_name: str) -> Any:
        cls = spec["classes"].get(cls_key)
        check(cls is not None, f"missing class {cls_key}")
        for f in cls["fields"]:
            if f["name"] == field_name:
                return f["effective_default"]
        raise RuntimeError(f"self-check failed: missing {cls_key}.{field_name}")

    check(field_default("mdclass:CommonModule", "returnValuesReuse") == "DontUse", "CommonModule.returnValuesReuse")
    check(field_default("mdclass:CommonModule", "server") == "false", "CommonModule.server")
    check(field_default("mdclass:Document", "posting") == "Allow", "Document.posting")
    check(field_default("mdclass:BasicForm", "formType") == "Managed", "BasicForm.formType")
    check(field_default("mdclass:AccumulationRegister", "registerType") == "Balance", "AccumulationRegister.registerType")
    check(field_default("mdclass:InformationRegister", "writeMode") == "Independent", "InformationRegister.writeMode")
    check(field_default("mdclass:InformationRegister", "informationRegisterPeriodicity") == "Nonperiodical", "InformationRegister.periodicity")
    check(field_default("distributionSupport:ParentConfigurationInfoItem", "used") == "true", "Distr.used")
    check(field_default("distributionSupport:ParentConfigurationInfoItem", "userMode") == "ChangesNotAllowed", "Distr.userMode")
    check(field_default("distributionSupport:ParentConfigurationInfoItem", "parentMode") == "FreeMode", "Distr.parentMode")
    check(spec["namespaces"].get("http://g5.1c.ru/v8/dt/metadata/mdclass") == "mdclass", "mdclass ns")
    check(spec["namespaces"].get("http://g5.1c.ru/v8/dt/form") == "form", "form ns")
    check(spec["namespaces"].get("http://g5.1c.ru/v8/dt/distribution/model") == "distributionSupport", "distr ns")
    check("http://g5.1c.ru/v8/dt/rights" in spec["namespaces"], "rights ns")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--schemas-dir", type=Path, help="Directory with extracted .xcore files")
    src.add_argument("--edt-car", type=Path, help="Path to 1c-edt-*.e1c.car archive")
    ap.add_argument("--output", type=Path, help="Write JSON spec to file (default: stdout summary)")
    ap.add_argument("--self-check", action="store_true", help="Assert key EDT 2026.2.2 EMF defaults")
    args = ap.parse_args()

    sources = (
        load_sources_from_dir(args.schemas_dir)
        if args.schemas_dir
        else load_sources_from_car(args.edt_car)
    )
    if not sources:
        print("no .xcore sources found", file=sys.stderr)
        return 1

    spec = build_spec(sources)
    if args.self_check:
        self_check(spec)

    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(spec, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    else:
        print(
            json.dumps(
                {
                    "namespaces": len(spec["namespaces"]),
                    "enums": len(spec["enums"]),
                    "classes": len(spec["classes"]),
                    "self_check": "ok" if args.self_check else "skipped",
                },
                indent=2,
            )
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
