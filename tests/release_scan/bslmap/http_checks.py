"""HTTP-режим: подключение, вызов инструмента, чужой Host, остановка."""

from __future__ import annotations

import contextlib
import http.client
import json
import socket
import subprocess
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from . import stands
from .lab import Lab, panicked
from .server import Server, clean_env, crashed

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))  # запросы идут только на этот компьютер
INIT = {"method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bsl-map", "version": "1"}}}


def run(lab: Lab, binary: Path, ws: Path) -> None:
    root, home = stands.project(ws / "http"), ws / "home_http"
    env = clean_env(home)

    def start() -> tuple[int, subprocess.Popen]:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        with open(home / "http.txt", "wb") as err:
            return port, subprocess.Popen([str(binary), "mcp", "serve", "--profile", "workspace", "--mode", "http", "--port", str(port), "--source-dir", str(root), "--cache-dir", str(ws / "cache_http")], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=err, env=env)

    def post(msg: dict, sid: str | None = None, **headers: str) -> tuple[int, str | None, str]:
        head = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream", **({"Mcp-Session-Id": sid} if sid else {}), **headers}
        req = urllib.request.Request(f"http://127.0.0.1:{port}/mcp", json.dumps({"jsonrpc": "2.0", "id": 1, **msg}).encode(), head)
        limit = min(30, max(Server.until - time.monotonic(), 1))
        try:
            with OPENER.open(req, timeout=limit) as r:
                end, data = time.monotonic() + limit, b""
                while len(data) < 4000 and (chunk := r.read1(4000)):  # пустые строки во время долгого вызова - ещё не ответ
                    data += chunk
                    if time.monotonic() > end:
                        raise TimeoutError(f"нет ответа за {limit:.0f} с")
                return r.status, r.headers.get("Mcp-Session-Id"), data.decode("utf-8", "replace")
        except urllib.error.HTTPError as x:
            with x:
                return x.code, None, x.read(300).decode("utf-8", "replace")
        except (OSError, http.client.HTTPException) as x:  # второе - ответ оборван на середине
            why = getattr(x, "reason", x)
            return 0, None, f"{'нет ответа' if isinstance(why, (TimeoutError, socket.timeout)) else 'соединение разорвано'}: {x!r}"
    kw: dict[str, Any] = {"tool": "http", "area": "tool"}
    log = lambda: (home / "http.txt").read_text(encoding="utf-8", errors="replace").strip()  # noqa: E731
    port, p = start()
    try:
        code, sid, text = 0, None, ""
        end = time.monotonic() + min(90, max(Server.until - time.monotonic(), 1))
        while time.monotonic() < end:
            code, sid, text = post(INIT)
            if code:
                break
            if p.poll() is not None:
                if "AddrInUse" not in log():
                    break
                port, p = start()  # порт успел занять кто-то другой
            time.sleep(0.25)
        started = bool(code)
        lab.add("http.initialize", "Подключение по HTTP", code == 200 and bool(sid), sev="crit", cause="http", expected="код 200 и Mcp-Session-Id", actual=f"код {code} {text[:300]}", **kw)
        code, _, text = post({"method": "tools/call", "params": {"name": "outline", "arguments": {"path": "CommonModules/Цены/Ext/Module.bsl", "root_id": ""}}}, sid)
        lab.add("http.call", "Вызов инструмента по HTTP", code == 200 and "Пересчитать" in text, cause="http", expected="карта модуля Цены", actual=f"код {code} {text[:300]}", **kw)
        for _ in range(5):  # отказ приходит раньше, чем прочитан запрос, и система может разорвать соединение до ответа
            code, _, text = post(INIT, Host="evil.example")
            if code or text.startswith("нет ответа"):
                break
        lab.add("http.host", "Чужой Host отклонён", code in (400, 403, 421), cause="http", expected="код 403", actual=f"код {code} {text[:200]}", **kw)
        if not code:  # соединение рвёт и живой сервер, а упавшему нужно время, чтобы завершиться
            with contextlib.suppress(subprocess.TimeoutExpired):
                p.wait(5)
        if p.poll() is not None or not started or text.startswith("нет ответа"):
            lab.fallen.append(("http: " if code else f"http: {text}. ") + log()[-600:])
    finally:
        p.terminate()
        try:
            code = p.wait(30)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
            code = "не остановился"
        lab.panics["http"] = panicked(log())
    lab.add("http.stop", "По сигналу сервер останавливается", code in (0, 1, -15), crash=crashed(code), sev="minor", cause="http", expected="выход за 30 с", actual=f"код {code}", **kw)
