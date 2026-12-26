"""Режим редактора: несколько опорных запросов LSP на том же эталоне."""

from __future__ import annotations

import json
import queue
import subprocess
import threading
import time
from pathlib import Path
from typing import Any
from urllib.parse import unquote

from . import model as m, stands
from .bsltext import methods, regions, strip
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


def places(r: Any) -> list[tuple[str, int]]:
    """(модуль, строка) каждого места из ответа."""
    at = [x.get("location") or x for x in (r if isinstance(r, list) else [r])]
    return sorted((unquote(x.get("uri") or x["targetUri"]).split("/")[-3], (x.get("range") or x["targetSelectionRange"])["start"]["line"]) for x in at)


def names(rows: list[dict]) -> list[str]:
    return [n for x in rows for n in (x["name"], *names(x.get("children") or []))]


def folds(text: str) -> list[tuple[int, int]]:
    """Что можно свернуть: область, метод, комментарий от двух строк."""
    lines, out, open_ = text.split("\n"), [], []
    for i, line in enumerate(lines):
        word = line.strip().lower()
        if word.startswith(("#область", "функция", "процедура")):
            open_.append(i)
        elif word.startswith(("#конецобласти", "конецфункции", "конецпроцедуры")):
            out.append((open_.pop(), i))
        elif word.startswith("//") and i + 1 < len(lines) and lines[i + 1].strip().startswith("//") and (i == 0 or not lines[i - 1].strip().startswith("//")):
            out.append((i, next((n for n in range(i, len(lines)) if not lines[n].strip().startswith("//")), len(lines)) - 1))
    return sorted(out)


def painted(data: list[int], text: str) -> bool:
    """Раскраска: по пять чисел на слово, слова идут по порядку и не выходят за текст."""
    lines, line, ch = text.split("\n"), 0, 0
    for i in range(0, len(data), 5):
        down, right, size = data[i:i + 3]
        line, ch = line + down, right if down else ch + right
        if i and not down and right <= 0 or not size or line >= len(lines) or ch + size > len(lines[line]):
            return False
    return bool(data) and len(data) % 5 == 0


def fits(test: Any, r: Any) -> bool:
    try:
        return bool(test(r))
    except (KeyError, TypeError, AttributeError, IndexError, ValueError):  # ответа ещё нет или он другой формы
        return False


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
        price, calls = m.M_PRICES, [("Запуск", i, line) for i, line in enumerate(strip(m.M_CALLS).split("\n")) if ".пересчитать(" in line.lower()]
        # Модуль в переменной и параметр с именем модуля разбирают calls.ЧерезПеременную и calls.ОдноимённыйПараметр: здесь такие места могут быть, а могут не быть
        last = max(x["line"] for x in methods(m.M_CALLS) if "Цены" in x["params"])
        every, sure = [c[:2] for c in calls], [c[:2] for c in calls if "\tцены." in c[2].lower() and c[1] < last]
        named = [(path.split("/")[-3], x["line"]) for path, text in m.dump_files().items() if path.endswith(".bsl") for x in methods(text) if "пересчитать" in x["name"].lower()]
        doc = {"textDocument": {"uri": uri("Цены")}}
        asks = [("definition", "textDocument/definition", at("Запуск", 1, 8), lambda r: places(r) == [("Цены", 10)], "переход к Цены.Пересчитать"), ("hover", "textDocument/hover", at("Запуск", 1, 8), lambda r: "пересчит" in json.dumps(r["contents"], ensure_ascii=False).lower(), "подсказка с описанием"),
                ("references", "textDocument/references", {**at("Цены", 10, 12), "context": {"includeDeclaration": False}}, lambda r: len(places(r)) == len(set(places(r))) and set(sure) <= set(places(r)) <= set(every), "вхождения в модуле Запуск"),
                ("documentSymbol", "textDocument/documentSymbol", doc, lambda r: sorted(names(r)) == sorted([x["name"] for x in methods(price)] + [n for n, _ in regions(price)]), "все методы модуля"),
                ("completion", "textDocument/completion", at("Запуск", 1, 6), lambda r: sorted(x["label"] for x in (r["items"] if isinstance(r, dict) else r)) == sorted(x["name"] for x in methods(price) if x["export"]), "экспортные методы модуля Цены"),
                ("workspaceSymbol", "workspace/symbol", {"query": "Пересчитать"}, lambda r: places(r) == sorted(named) and all("пересчитать" in x["name"].lower() for x in r), "метод Пересчитать"),
                ("foldingRange", "textDocument/foldingRange", doc, lambda r: sorted((x["startLine"], x["endLine"]) for x in r) == folds(price), "области сворачивания"), ("semanticTokens", "textDocument/semanticTokens/full", doc, lambda r: painted(r["data"], price), "раскраска")]
        for key, method, params, test, title in asks:
            r: Any = None
            for _ in range(60):
                r = s.ask(method, params, 20)
                if fits(test, r) or (isinstance(r, dict) and "завершился" in str(r.get("error"))):
                    break
                time.sleep(0.3)
            lab.add(f"lsp.{key}", f"{method.split('/', 1)[1]}: {title}", fits(test, r), tool="lsp", param=None, expected=f"{title}, без лишнего и повторов", actual=json.dumps(r, ensure_ascii=False)[:600], **kw)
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
