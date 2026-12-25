"""Независимый разбор модуля: с ним сверяются карта файла, граф и ссылки."""

from __future__ import annotations

import re

DECL = re.compile(r"(?im)^[ \t\ufeff]*(?:Асинх[ \t]+|Async[ \t]+)?(Процедура|Функция|Procedure|Function)[ \t]+(\w+)\s*\(")
END = re.compile(r"(?i)\b(КонецПроцедуры|КонецФункции|EndProcedure|EndFunction)\b")
EXPORT = re.compile(r"(?i)\s*(Экспорт|Export)\b")


def strip(t: str) -> str:
    """Строки и комментарии заменены пробелами той же длины."""
    out, i, n, instr = list(t), 0, len(t), False
    while i < n:
        c = t[i]
        if instr:
            if c == '"':
                if t[i + 1:i + 2] == '"':
                    out[i] = out[i + 1] = " "
                    i += 2
                    continue
                instr = False
            elif c == "\n":
                j = i + 1
                while j < n and t[j] in " \t":
                    j += 1
                if t[j:j + 1] != "|":
                    instr = False
            else:
                out[i] = " "
        elif c == '"':
            instr = True
        elif t[i:i + 2] == "//":
            while i < n and t[i] != "\n":
                out[i] = " "
                i += 1
            continue
        i += 1
    return "".join(out)


def methods(text: str) -> list[dict]:
    """Методы модуля. at: [строка, символ, строка, символ] имени, box: то же для всего метода с аннотациями над ним."""
    s, lines, out = strip(text), text.split("\n"), []
    place = lambda i: [s.count("\n", 0, i), i - s.rfind("\n", 0, i) - 1]  # noqa: E731
    for d in DECL.finditer(s):
        end, line = s.index(")", d.end()), s.count("\n", 0, d.start(2))
        given = [text[d.end() + sum(len(p) + 1 for p in s[d.end():end].split(",")[:i]):][:len(p)].strip() for i, p in enumerate(s[d.end():end].split(","))] if s[d.end():end].strip() else []
        params = [re.sub(r"(?i)^\s*(Знач|Val)\s+", "", p).split("=")[0].strip() for p in given]
        public, first, last = EXPORT.match(s, end + 1), line, END.search(s, end)
        while first and lines[first - 1].lstrip().startswith("&"):
            first -= 1
        box = [first, len(lines[first]) - len(lines[first].lstrip()), *place(last.end() if last else len(s))]
        out.append({"name": d[2], "kind": "function" if d[1].lower() in ("функция", "function") else "procedure", "line": line, "params": params, "export": bool(public), "at": [*place(d.start(2)), *place(d.end(2))], "box": box,
                    "head": text[s.rfind("\n", 0, d.start(2)) + 1:public.end() if public else end + 1], "source": text[s.rfind("\n", 0, d.start(2)) + 1:last.end() if last else len(s)],
                    "values": [(bool(re.match(r"(?i)(Знач|Val)\s", p)), p.partition("=")[2].strip()) for p in given]})
    return out


def regions(text: str) -> list[tuple[str, int]]:
    s = strip(text)
    return [(r[1], s.count("\n", 0, r.start(1))) for r in re.finditer(r"(?im)^[ \t]*#(?:Область|Region)[ \t]+(\w+)", s)]


def areas(text: str) -> list[dict]:
    """Области с местом имени и всей области, вместе с именами внешних: «Внешняя/Вложенная»."""
    s, out, open_ = strip(text), [], []
    for r in re.finditer(r"(?im)^[ \t]*#(Область|Region|КонецОбласти|EndRegion)\b(?:[ \t]+(\w+))?", s):
        line = s.count("\n", 0, r.start(1))
        shift = s.rfind("\n", 0, r.start(1)) + 1
        if r[2]:
            out.append({"name": "/".join([*(x["name"].split("/")[-1] for x in open_), r[2]]), "at": [line, r.start(2) - shift, line, r.end(2) - shift], "box": [line, r.start(1) - 1 - shift]})
            open_.append(out[-1])
        elif open_:
            open_.pop()["box"] += [line, r.end(1) - shift]
    return [x for x in out if len(x["box"]) == 4]
