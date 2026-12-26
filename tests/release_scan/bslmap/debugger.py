"""Инструмент debug против поддельного сервера отладки 1С: каждый параметр обязан дойти до него или изменить ответ.

Адреса и имена элементов повторяют crates/bsl-debug. Остановлены два сеанса: один в клиенте, другой на сервере.
"""

from __future__ import annotations

import base64
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from . import model as m, stands
from .effects import ROOT, cut
from .lab import Answer, Lab

CLIENT, SERVER = m.uuid("сеанс клиента"), m.uuid("сеанс сервера")
TARGETS = ((CLIENT, "ManagedClient"), (SERVER, "Server"))
FRAMES = (("ОбщегоНазначения", "ОкруглитьСумму", 5), ("Цены", "Пересчитать", 12))  # первым - текущий уровень стека
LOCALS = (("Сумма", "Число", "12,3456"), ("Наценка", "Число", "1,2"))  # по переменной на уровень


def module_id(name: str) -> str:
    return re.search(r'uuid="([^"]+)"', str(m.dump_files()[f"CommonModules/{name}.xml"]))[1]  # type: ignore[index]


def one(body: str, tag: str) -> str:
    """Текст первого элемента с таким именем."""
    found = re.search(rf"<(?:\w+:)?{tag}(?: [^>]*)?>([^<]*)<", body)
    return found[1] if found else ""


def b64(text: str) -> str:
    return base64.b64encode(text.encode("utf-8")).decode()


def reply(cmd: str, body: str) -> str:
    level = int(one(body, "stackLevel") or 0)
    if cmd == "attachDebugUI":
        return "<result>registered</result>"
    if cmd == "getDbgTargets":
        return "".join(f"<id><id>{i}</id><infoBaseAlias>{one(body, 'infoBaseAlias')}</infoBaseAlias><targetType>{t}</targetType></id>" for i, t in TARGETS)
    if cmd == "getDbgAllTargetStates":
        return "".join(f"<item><targetID><id>{i}</id><targetType>{t}</targetType></targetID><state>StopOnNextLine</state></item>" for i, t in TARGETS)
    if cmd == "getCallStack":  # платформа начинает с самого дальнего вызова
        return "".join(f"<callStack><moduleID><objectID>{module_id(n)}</objectID><propertyID>d5963243-262e-4398-b4d7-fb16d06484f6</propertyID></moduleID><lineNo>{line}</lineNo><presentation>{b64(f'{n}.{f}')}</presentation></callStack>"
                       for n, f, line in reversed(FRAMES))
    if cmd in ("evalLocalVariables", "evalExpr"):
        name, kind, value = LOCALS[level]
        if cmd == "evalExpr":
            name, kind, value = "", "Строка", "длинное значение " * 200 if one(body, "expression") == "ДлинноеЗначение" else f"{one(body, 'expression')} на уровне {level}"
        return f"<valueOfContextPropInfo><propInfo><propName>{name}</propName></propInfo><valueInfo><typeName>{kind}</typeName><pres>{b64(value)}</pres></valueInfo></valueOfContextPropInfo>"
    return ""


class FakeDebug:
    def __init__(self) -> None:
        self.log: list[tuple[str, str]] = []
        outer = self

        class H(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode("utf-8", "replace")
                cmd = re.split("[=&]", self.path)[1]
                if cmd != "pingDebugUIParams":
                    outer.log.append((cmd, body))
                inner = reply(cmd, body)
                data = f"<response>{inner}</response>".encode() if inner else b""
                try:
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except OSError:
                    pass

            def log_message(self, *_: Any) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.http.daemon_threads = True
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.port = self.http.server_port

    def close(self) -> None:
        self.http.shutdown()
        self.http.server_close()


def run(lab: Lab, binary: Path, ws: Path) -> None:
    if not lab.has("debug"):
        return
    fake = FakeDebug()
    try:
        root = stands.project(ws / "debug", more=m.extension_files(ROOT + "/"))
        lab.start("debug", binary, stands.workspace(root, ws / "cache_debug"), ws)
        steps(lab, fake, root)
    finally:
        fake.close()


def steps(lab: Lab, fake: FakeDebug, root: Path) -> None:
    def ask(action: str, keep: bool = False, **args: Any) -> tuple[Answer, dict[str, str]]:
        """Ответ и что при этом ушло серверу отладки: {команда: тело}."""
        start = len(fake.log)
        return lab.call("debug", "debug", {"action": action, **args}, keep=keep, again=True), dict(fake.log[start:])

    def effect(param: str, want: str, call: Answer, *ok: Any, sent: str = "") -> None:
        if lab.has("debug", param):
            lab.add(f"debug.{param}.effect", f"{param} действует", all(ok), tool="debug", param=param, area="param", cause="param-no-effect", call=call, expected=want, actual=call.short() + (f"\n\nСерверу отладки ушло: {sent[-600:]}" if sent else ""))

    def answer(cid: str, title: str, want: str, call: Answer, *ok: Any) -> None:
        lab.add(f"debug.{cid}", title, all(ok), tool="debug", cause="debug", call=call, expected=want)

    at = {"host": "127.0.0.1", "port": fake.port, "infobase": "Торговля"}  # порт назван всегда: без него программа пошла бы к настоящему серверу отладки
    for action, args in (("attach", {k: v for k, v in at.items() if k != "port"}), ("set_breakpoint", {"module": "ОбщийМодуль.Цены", "line": 5}), ("step", {"direction": "in"}), ("eval", {"expression": "1"})):
        for p in args:
            a, _ = ask(action, **({"port": fake.port} if action == "attach" else {}), **{k: v for k, v in args.items() if k != p})
            lab.add(f"debug.{p}.required", f"Без {p} сказано, чего не хватает", a.refuses(p), tool="debug", param=p, area="param", cause="refusal-silent", call=a, expected=f"отказ, где назван {p}")

    def frames(a: Answer) -> bool:
        """Стек в ответе ровно тот, что прислал сервер отладки."""
        return re.findall(r"(?m)^\s*(\d+)[.:] (\S+) .*?(\d+)\)$", a.text) == [(str(i), f"{n}.{f}", str(line)) for i, (n, f, line) in enumerate(FRAMES)]

    def modules(a: Answer) -> int:
        found = re.search(r"Modules indexed: (\d+)", a.text)
        return int(found[1]) if found else 0

    # Сеанс 1: только серверные сеансы, корень - одно расширение.
    a, sent = ask("attach", **at, auto_attach=["Server"], config_root=str(root / ROOT))
    narrow, types = a, re.findall(r"targetType[^>]*>([^<]+)<", sent.get("setAutoAttachSettings", ""))
    effect("auto_attach", "подключён только сеанс типа Server", a, types == ["Server"], "Attached: 1 of 2" in a.text, sent=sent.get("setAutoAttachSettings", ""))
    ask("disconnect")
    # Сеанс 2: всё по умолчанию и расширение.
    a, sent = ask("attach", **at, extensions=[["Доработки", str(root / ROOT)]])
    effect("host", "запрос attachDebugUI пришёл на названный адрес", a, "attachDebugUI" in sent, a.ok)
    effect("port", "запрос attachDebugUI пришёл на названный порт", a, "attachDebugUI" in sent, a.ok)
    effect("infobase", "в запросе база «Торговля»", a, one(sent.get("attachDebugUI", ""), "infoBaseAlias") == "Торговля", sent=sent.get("attachDebugUI", ""))
    effect("config_root", "прочитаны модули названного корня, их меньше", narrow, 0 < modules(narrow) < modules(a))
    answer("attach", "attach называет остановленные сеансы", "оба сеанса и их типы", a, "Attached: 2 of 2" in a.text, sorted(re.findall(r"(?m)^- (\w+) ([0-9a-f-]{36}) ", a.text)) == sorted((t, i) for i, t in TARGETS))
    b, sent = ask("set_breakpoint", module="ОбщийМодуль.др_Цены", line=2)
    effect("extensions", "точка останова ставится в модуле расширения Доработки", b, b.ok, one(sent.get("setBreakpoints", ""), "extensionName") == "Доработки", sent=sent.get("setBreakpoints", ""))
    ask("remove_breakpoint", module="ОбщийМодуль.др_Цены", line=2)
    b, sent = ask("set_breakpoint", module="ОбщийМодуль.Цены", line=7, condition="Цена > 100")
    body = sent.get("setBreakpoints", "")
    effect("module", "точка останова в модуле Цены", b, b.ok, one(body, "objectID") == module_id("Цены"), sent=body)
    effect("line", "точка останова в строке 7", b, one(body, "line") == "7", sent=body)
    effect("condition", "условие ушло серверу отладки", b, "Цена &gt; 100" in body or "Цена > 100" in body, sent=body)
    b, sent = ask("remove_breakpoint", module="ОбщийМодуль.Цены", line=7)
    answer("remove", "remove_breakpoint снимает точку", "серверу ушёл список без точек", b, b.ok, "setBreakpoints" in sent, "<line>" not in sent.get("setBreakpoints", "<line>"))
    first, _ = ask("wait_stop", timeout_secs=0)
    b, sent = ask("wait_stop")
    effect("timeout_secs", "с нулём ответ сразу и без стека, без него стек запрошен", first, CLIENT in first.text, "Пересчитать" not in first.text, "Пересчитать" in b.text)
    answer("stop", "Остановка: модуль, строка и сеанс", "модуль ОбщегоНазначения, строка 5, сеанс сервера", b, "ОбщегоНазначения" in b.text, "Line: 5" in b.text, SERVER in b.text, frames(b))
    b, _ = ask("stack_trace", keep=True)
    answer("stack", "Стек начинается с текущего вызова", "ОкруглитьСумму, затем Пересчитать, других вызовов нет", b, frames(b), re.findall(r"\((\d+) frames", b.text) in ([], [str(len(FRAMES))]))
    b, _ = ask("locals", keep=True)
    c, sent = ask("locals", stack_level=1)
    answer("locals", "Переменные: имя, тип, значение", "Сумма, Число, 12,3456", b, [r for r in b.text.split("\n") if r.startswith("|")][2:] == ["| Сумма | Число | 12,3456 |"])
    effect("stack_level", "переменные второго уровня: Наценка", c, "Наценка" in c.text, "Сумма" not in c.text, one(sent.get("evalLocalVariables", ""), "stackLevel") == "1", sent=sent.get("evalLocalVariables", ""))
    b, sent = ask("eval", expression="Сумма * 2", keep=True)
    effect("expression", "выражение ушло серверу, значение показано", b, "Сумма * 2 на уровне 0" in b.text, one(sent.get("evalExpr", ""), "expression") == "Сумма * 2", sent=sent.get("evalExpr", ""))
    long, _ = ask("eval", expression="ДлинноеЗначение")
    b, _ = ask("eval", expression="ДлинноеЗначение", max_output_tokens=100)
    effect("max_output_tokens", "короче и с пометкой об усечении", b, cut(b, long))
    if lab.has("debug", "direction"):
        b, _ = ask("step", direction="боком", target=CLIENT)
        lab.add("debug.direction.bad_value", "direction: о неверном значении сказано", b.refuses("боком", "direction", "next"), tool="debug", param="direction", area="param", cause="bad-value", call=b, expected="отказ, где названо «боком», direction или верные значения")
    b, sent = ask("step", direction="out", target=CLIENT)
    body = sent.get("step", "")
    effect("direction", "серверу ушёл шаг StepOut", b, one(body, "action") == "StepOut", sent=body)
    effect("target", "шаг сделал названный сеанс, а не последний остановленный", b, CLIENT in body, SERVER not in body, sent=body)
    b, sent = ask("continue")
    answer("continue", "continue продолжает последний остановленный сеанс", "Continue для сеанса сервера", b, one(sent.get("step", ""), "action") == "Continue", SERVER in sent.get("step", ""))
    b, sent = ask("disconnect")
    effect("action", "disconnect снимает отладчик: серверу ушёл detachDebugUI", b, b.ok, "detachDebugUI" in sent)
