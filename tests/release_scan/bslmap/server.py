"""Клиент MCP по stdio: запускает сервер в отдельном кэше и разбирает ответы."""

from __future__ import annotations

import json
import os
import queue
import shutil
import subprocess
import threading
import time
import weakref
from pathlib import Path
from typing import Any

# Настройки пользователя, которые меняют ответы. Прокси увёл бы запросы к поддельной базе с этого компьютера.
FOREIGN = ("BSL_", "ONEC", "EMBEDDING", "NAPARNIK", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY")


def write(root: Path, files: dict[str, str | bytes]) -> Path:
    for rel, text in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(text if isinstance(text, bytes) else text.encode("utf-8"))
    return root


def remove(path: Path) -> None:
    """Удалить временную папку. Windows отпускает файлы завершённого процесса не сразу, поэтому попыток несколько."""
    for wait in (0, 0.5, 1, 3):
        time.sleep(wait)
        shutil.rmtree(path, ignore_errors=True)
        if not path.exists():
            return
    print(f"Временная папка не удалилась: {path}")


def clean_env(home: Path, **more: str) -> dict[str, str]:
    """Окружение без настроек пользователя: свой домашний каталог, без переменных BSL_* и ключей."""
    local, roaming = home / "AppData" / "Local", home / "AppData" / "Roaming"
    for p in (local, roaming):  # Windows не отдаёт программе папку, которой нет, и сервер HTTP без неё не запустится
        p.mkdir(parents=True, exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(FOREIGN)}
    env.update({k: str(home) for k in ("HOME", "USERPROFILE", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR")})
    # Справку установленной 1С не читать: ответы зависели бы от компьютера, а первый запуск ждал бы её минуты.
    env.update(LOCALAPPDATA=str(local), APPDATA=str(roaming), BSL_PLATFORM_PATH=str(home / "no-platform"), BSL_PLATFORM_HELP_CACHE_DIR=str(home / "platform-help"))
    return {**env, **more}


class Down(RuntimeError):
    """Программа упала или зависла: это не сбой проверки, и повтором прогона он не снимается."""


class Server:
    until = float("inf")  # когда кончается время прогона: дальше сервер считается зависшим
    cancelled = False
    running: "weakref.WeakSet[Server]" = weakref.WeakSet()

    @classmethod
    def cancel(cls) -> None:
        """Прогон отменён: на уборку остаются секунды, поэтому серверы завершаем, а новые не запускаем."""
        cls.cancelled, cls.until = True, 0
        for sv in list(cls.running):
            sv.proc.kill()

    def __init__(self, binary: Path, args: list[str], home: Path, env: dict[str, str] | None = None, start_timeout: float = 60):
        if Server.cancelled:
            raise Down("прогон отменён")
        self.home = home
        self.env = clean_env(home, **(env or {}))
        self.err = open(home / "stderr.txt", "ab")
        self.started = time.monotonic()
        self.proc = subprocess.Popen([str(binary), *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err, env=self.env, cwd=home)
        Server.running.add(self)
        self.inbox: "queue.Queue[dict | None]" = queue.Queue()
        self.junk: list[str] = []
        self.n = self.late = 0
        self.closed = self.stuck = False
        self.lock = threading.RLock()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()
        init = self.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bsl-map", "version": "1"}}, start_timeout)
        if "result" not in init or not isinstance(init["result"], dict):
            self.close()
            raise Down(f"initialize не удался: {json.dumps(init, ensure_ascii=False)[:400]}")
        self.info = init["result"]
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _read(self) -> None:
        for raw in self.proc.stdout:  # type: ignore[union-attr]
            try:
                msg = json.loads(raw)
            except ValueError:
                msg = None
            if isinstance(msg, dict):
                self.inbox.put(msg)
            else:
                self.junk.append(raw.decode("utf-8", "replace")[:300])
        self.inbox.put(None)

    @property
    def alive(self) -> bool:
        return self.proc.poll() is None

    def tail(self, limit: int = 600) -> str:
        return (self.home / "stderr.txt").read_text(encoding="utf-8", errors="replace").strip()[-limit:]

    def send(self, obj: dict) -> None:
        try:
            self.proc.stdin.write(json.dumps(obj, ensure_ascii=False).encode("utf-8") + b"\n")  # type: ignore[union-attr]
            self.proc.stdin.flush()  # type: ignore[union-attr]
        except (OSError, ValueError):
            pass  # процесс уже завершился: это покажет следующий вызов

    def halt(self, why: str) -> None:
        self.err.write(f"{why}, сканер его остановил\n".encode())
        self.err.flush()
        self.proc.kill()

    def request(self, method: str, params: Any = None, timeout: float = 30) -> dict:
        with self.lock:
            if time.monotonic() > Server.until and self.alive:  # отвечает, но так медленно, что прогон не закончить
                self.late += 1
                self.halt("время прогона вышло, сервер отвечает слишком долго")
                return {"timeout": timeout}
            self.n += 1
            i = self.n
            limit = min(timeout, max(Server.until - time.monotonic(), 1))
            payload = {"jsonrpc": "2.0", "id": i, "method": method, **({"params": params} if params is not None else {})}
            writer = threading.Thread(target=self.send, args=(payload,), daemon=True)
            writer.start()
            writer.join(limit)
            if writer.is_alive():
                self.stuck = True
                self.late += 1
                if self.alive:
                    self.halt("запись запроса в stdin зависла")
                return {"timeout": timeout}
            end = time.monotonic() + min(timeout, max(Server.until - time.monotonic(), 1))
            while True:
                try:
                    if time.monotonic() > end:  # уведомления идут, а ответа нет
                        raise queue.Empty
                    r = self.inbox.get(timeout=max(0.01, end - time.monotonic()))
                except queue.Empty:
                    self.late += 1
                    over = time.monotonic() > Server.until
                    if (self.late > 1 or over) and self.alive:  # завис: дальше каждый вызов ждал бы столько же
                        self.halt("время прогона вышло, сервер отвечает слишком долго" if over else "сервер дважды подряд не ответил")
                    return {"timeout": timeout}
                if r is None:
                    self.inbox.put(None)
                    try:
                        return {"dead": self.proc.wait(5)}
                    except subprocess.TimeoutExpired:  # вывод закрыт, ответов больше не будет, а процесс остался
                        self.proc.kill()
                        return {"dead": self.proc.wait()}
                if r.get("id") == i:
                    self.late = 0
                    return r

    def tools(self) -> list[dict]:
        return (self.request("tools/list", {}).get("result") or {}).get("tools") or []

    def call(self, tool: str, args: Any = None, timeout: float = 30) -> dict[str, Any]:
        t = time.monotonic()
        r = self.request("tools/call", {"name": tool, **({"arguments": args} if args is not None else {})}, timeout)
        return self.said(r, round((time.monotonic() - t) * 1000))

    def burst(self, calls: list[tuple[str, Any]], timeout: float = 60) -> list[dict[str, Any]]:
        """Вызовы уходят все сразу, не дожидаясь ответов, а ответы приходят в любом порядке. Завис ли сервер, решает следующий одиночный вызов."""
        with self.lock:
            first, got, end, lost = self.n + 1, {}, min(time.monotonic() + timeout, Server.until), {"timeout": timeout}
            self.n += len(calls)
            mine = range(first, self.n + 1)
            msgs = [{"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": tool, "arguments": args}} for i, (tool, args) in zip(mine, calls)]
            threading.Thread(target=lambda: [self.send(x) for x in msgs], daemon=True).start()
            while len(got) < len(calls) and time.monotonic() < end:
                try:
                    r = self.inbox.get(timeout=max(0.01, end - time.monotonic()))
                except queue.Empty:
                    break
                if r is None:
                    self.inbox.put(None)
                    lost = {"dead": self.proc.poll()}
                    break
                if r.get("id") in mine:
                    got[r["id"]] = r
            if len(got) == len(calls):
                self.late = 0
            elif "timeout" in lost:
                self.late += 1
                over = time.monotonic() > Server.until
                if (self.late > 1 or over) and self.alive:
                    self.halt("время прогона вышло, сервер отвечает слишком долго" if over else "сервер дважды подряд не ответил")
            return [self.said(got.get(i, lost), 0) for i in mine]

    @staticmethod
    def said(r: dict, ms: int) -> dict[str, Any]:
        """Сообщение протокола → вид ответа, текст и structuredContent."""
        if "result" in r:
            x = r["result"]
            return {"kind": "refusal" if x.get("isError") else "ok", "text": "\n".join(c.get("text", "") for c in x.get("content", [])), "sc": x.get("structuredContent"), "ms": ms}
        if "error" in r:
            e = r["error"]
            return {"kind": "protocol", "text": e.get("message", "") + (" " + json.dumps(e["data"], ensure_ascii=False) if e.get("data") else ""), "sc": None, "ms": ms}
        return {"kind": "timeout" if "timeout" in r else "dead", "text": json.dumps(r), "sc": None, "ms": ms}

    def close(self) -> int | None:
        self.closed = True
        if self.stuck:
            if self.alive:
                self.proc.kill()
        else:
            try:
                self.proc.stdin.close()  # type: ignore[union-attr]
            except OSError:
                pass
        try:
            code = self.proc.wait(15)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            code = None
        self.reader.join(5)
        if not self.reader.is_alive():
            self.proc.stdout.close()  # type: ignore[union-attr]
        self.err.close()
        return code

    def __enter__(self) -> "Server":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()


def crashed(code: Any) -> bool:
    """Код возврата упавшей программы: сигнал, паника Rust, исключение Windows."""
    return isinstance(code, int) and (code < 0 or code == 101 or code >= 0xC0000000)


def ready(sv: Server, limit: float = 90, reference: bool = False) -> float | None:
    """Ждёт готовности графа, резидентной базы и поиска. Возвращает секунды от запуска или None.

    Если сервер пять секунд подряд отвечает failed, ждать дальше незачем."""
    end = time.monotonic() + limit
    fine = time.monotonic()
    while time.monotonic() < end and sv.alive:
        if reference:
            states = [(sv.call("search", {"action": "status"})["sc"] or {}).get("state")]
        else:
            states = [(sv.call(t, {"action": "status"})["sc"] or {}).get("state") for t in ("search", "graph", "diagnostics")]
        if all(s == "ready" for s in states):
            return round(time.monotonic() - sv.started, 1)
        if "failed" not in states:
            fine = time.monotonic()
        elif time.monotonic() - fine > 5:
            return None
        time.sleep(0.1)
    return None
