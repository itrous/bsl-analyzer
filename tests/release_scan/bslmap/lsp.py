"""Режим редактора: несколько опорных запросов LSP на том же эталоне."""

from __future__ import annotations

import json
import queue
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

from . import model as m, stands
from .lab import Lab, panicked
from .server import Server, clean_env, crashed


class Lsp:
    def __init__(self, binary: Path, root: Path, home: Path):
        with open(home / "lsp.txt", "wb") as err:
            self.proc = subprocess.Popen([str(binary), "lsp", "--mode", "stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, env=clean_env(home), cwd=root)
        self.box: "queue.Queue[dict | None]" = queue.Queue()
        self.n = self.late = 0
        self.gone = False
        self.broken = ""
        self.notes: list[dict] = []
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self) -> None:
        try:
            self._messages()
        except (ValueError, OSError) as exc:  # не JSON или не та длина: где начнётся следующее сообщение, уже не узнать
            self.broken = f"ответ не разобрать: {exc}. "
            self.proc.kill()  # иначе запись в него встанет, когда заполнится канал
        finally:
            self.box.put(None)

    def _messages(self) -> None:
        f = self.proc.stdout
        while True:
            size = 0
            while True:
                line = f.readline()  # type: ignore[union-attr]
                if not line:
                    return
                if line in (b"\r\n", b"\n"):
                    break
                if line.lower().startswith(b"content-length:"):
                    size = int(line.split(b":")[1])
            self.box.put(json.loads(f.read(size)))  # type: ignore[union-attr]

    def send(self, obj: dict) -> None:
        data = json.dumps({"jsonrpc": "2.0", **obj}, ensure_ascii=False).encode("utf-8")
        try:
            self.proc.stdin.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)  # type: ignore[union-attr]
            self.proc.stdin.flush()  # type: ignore[union-attr]
        except OSError:
            pass

    def ask(self, method: str, params: Any, timeout: float = 20) -> Any:
        if time.monotonic() > Server.until and self.proc.poll() is None:  # отвечает, но так медленно, что прогон не закончить
            self.late += 1
            self.proc.kill()
            self.proc.wait()
        self.n += 1
        i = self.n
        self.send({"id": i, "method": method, "params": params})
        end = time.monotonic() + min(timeout, max(Server.until - time.monotonic(), 1))
        while True:
            try:
                if time.monotonic() > end:  # уведомления идут, а ответа нет
                    raise queue.Empty
                r = self.box.get(timeout=max(0.01, end - time.monotonic()))
            except queue.Empty:
                self.late += 1
                if (self.late > 1 or time.monotonic() > Server.until) and self.proc.poll() is None:  # завис: дальше каждый запрос ждал бы столько же
                    self.proc.kill()
                    self.proc.wait()
                return {"error": f"нет ответа за {timeout} с"}
            if r is None:
                self.box.put(None)  # и следующим запросам ждать нечего
                self.gone = True
                return {"error": "сервер завершился"}
            if r.get("id") == i and "method" not in r:
                self.late = 0
                return r.get("result") if "error" not in r else {"error": r["error"]}
            if "method" in r and "id" in r:  # запрос сервера к редактору
                self.send({"id": r["id"], "result": [None] * len(r["params"]["items"]) if r["method"] == "workspace/configuration" else None})
            else:
                self.notes.append(r)


def run(lab: Lab, binary: Path, ws: Path) -> None:
    root, home = stands.project(ws / "lsp"), ws / "home_lsp"
    home.mkdir(parents=True, exist_ok=True)
    s = Lsp(binary, root, home)
    uri = lambda name: (root / stands.SRC / f"CommonModules/{name}/Ext/Module.bsl").as_uri()  # noqa: E731
    at = lambda name, line, ch: {"textDocument": {"uri": uri(name)}, "position": {"line": line, "character": ch}}  # noqa: E731
    kw: dict[str, Any] = {"area": "tool", "cause": "lsp", "table": "Модули BSL"}
    try:
        init = s.ask("initialize", {"processId": None, "rootUri": root.as_uri(), "workspaceFolders": [{"uri": root.as_uri(), "name": "p"}], "capabilities": {"textDocument": {"hover": {"contentFormat": ["markdown"]}, "documentSymbol": {"hierarchicalDocumentSymbolSupport": True}, "publishDiagnostics": {}}}}, 40)
        lab.add("lsp.initialize", "Редактор подключается", isinstance(init, dict) and "capabilities" in init, tool="lsp", sev="crit", expected="capabilities", actual=json.dumps(init, ensure_ascii=False)[:400], **kw)
        s.send({"method": "initialized", "params": {}})
        for n, text in (("Запуск", m.M_CALLS), ("Цены", m.M_PRICES)):
            s.send({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri(n), "languageId": "bsl", "version": 1, "text": text}}})
        asks = [("definition", "textDocument/definition", at("Запуск", 1, 8), "%D0%A6%D0%B5%D0%BD%D1%8B/Ext", "переход к Цены.Пересчитать"), ("hover", "textDocument/hover", at("Запуск", 1, 8), "Пересчит", "подсказка с описанием"),
                ("references", "textDocument/references", {**at("Цены", 10, 12), "context": {"includeDeclaration": False}}, "%D0%97%D0%B0%D0%BF%D1%83%D1%81%D0%BA", "вхождения в модуле Запуск"),
                ("documentSymbol", "textDocument/documentSymbol", {"textDocument": {"uri": uri("Цены")}}, "НикемНеВызывается", "все методы модуля"), ("completion", "textDocument/completion", at("Запуск", 1, 6), "Курс", "экспортные методы модуля Цены"),
                ("workspaceSymbol", "workspace/symbol", {"query": "Пересчитать"}, "Пересчитать", "метод Пересчитать"), ("foldingRange", "textDocument/foldingRange", {"textDocument": {"uri": uri("Цены")}}, "startLine", "области сворачивания"),
                ("semanticTokens", "textDocument/semanticTokens/full", {"textDocument": {"uri": uri("Цены")}}, '"data": [0', "раскраска")]
        for key, method, params, want, title in asks:
            r: Any = None
            for _ in range(60):
                r = s.ask(method, params, 20)
                if want.lower() in json.dumps(r, ensure_ascii=False).lower() or (isinstance(r, dict) and "завершился" in str(r.get("error"))):
                    break
                time.sleep(0.3)
            lab.add(f"lsp.{key}", f"{method.split('/', 1)[1]}: {title}", want.lower() in json.dumps(r, ensure_ascii=False).lower(), tool="lsp", param=None, expected=title, actual=json.dumps(r, ensure_ascii=False)[:600], **kw)
        if s.gone or s.proc.poll() is not None:  # вывод закрывается чуть раньше, чем завершается процесс
            lab.fallen.append(("lsp: нет ответа. " if s.late else "lsp: ") + s.broken + (home / "lsp.txt").read_text(encoding="utf-8", errors="replace").strip()[-600:])
        s.ask("shutdown", None, 30)
        s.send({"method": "exit"})
        try:
            code: Any = s.proc.wait(30)
        except subprocess.TimeoutExpired:
            code = "не завершился"
        lab.add("lsp.exit", "После exit сервер завершается", code == 0, crash=crashed(code), tool="lsp", expected="код 0", actual=str(code), **{**kw, "sev": "minor"})
    finally:
        if s.proc.poll() is None:
            s.proc.kill()
            s.proc.wait()
        s.reader.join(5)
        lab.panics["lsp"] = panicked((home / "lsp.txt").read_text(encoding="utf-8", errors="replace"))
        for f in (s.proc.stdin, s.proc.stdout):
            try:
                f.close()  # type: ignore[union-attr]
            except OSError:
                pass
