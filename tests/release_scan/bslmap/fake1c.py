"""Поддельная база 1С: отвечает на адреса расширения BSL_Analyzer и записывает, что к ней пришло.

Правила ответов повторяют extension/src/HTTPServices/BSLAnalyzerService/Ext/Module.bsl.
Первый отрезок адреса выбирает сценарий: /ok — исправная база, остальные — сбои (см. FAULTS).
"""

from __future__ import annotations

import base64
import json
import re
import threading
import time
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

from . import model as m

PASSWORD = "Секрет-42"  # не «пароль»: это слово бывает и в совете, что проверить
FAULTS = {"e401": "неверный пароль: 401 и страница веб-сервера", "e403": "нет права: 403 и страница веб-сервера", "e404": "сервис не опубликован: 404 и пустое тело", "e500": "сбой платформы: 500 и HTML",
          "html": "200 и HTML вместо JSON", "cut": "оборванный JSON", "empty": "200 и пустое тело", "null": "200 и null", "slow": "ответ дольше предела ожидания"}
HTML = "<!DOCTYPE html><html><body><h1>1С:Предприятие</h1></body></html>"
LOG = {"columns": ["Дата", "Уровень", "ИмяПользователя", "Событие", "Комментарий"],
       "rows": [["2026-07-05T14:30:00", "Ошибка", "Администратор", "_$Data$_.Post", "Сбой проведения"], ["2026-07-05T09:00:00", "Информация", "Администратор", "_$Session$_.Start", ""],
                ["2026-07-04T18:00:00", "Предупреждение", "Кассир", "Обмен.Ошибка", "Файл не найден"]]}
ROWS = {"columns": ["Наименование", "Количество", "Дата"], "rows": [["Кресло | офисное", 2, "2026-07-05T00:00:00"], ["Стол\nписьменный", 1.5, "2026-07-06T00:00:00"], ["", True, None]]}


def items(rows: list[tuple]) -> list[dict]:
    return [{"name": n, "synonym": s, "type": m.ru_type(t)} for n, s, t in rows]


def structure(o: m.Obj) -> dict:
    return {"name": o.name, "full_name": o.ru, "synonym": o.syn, "СтандартныеРеквизиты": [{"name": "Ссылка", "synonym": "Ссылка", "type": o.ru}], "Реквизиты": items(o.attrs), "Измерения": items(o.dims),
            "Ресурсы": items(o.res), "ТабличныеЧасти": [{"name": n, "synonym": n, "attributes": items(rows)} for n, rows in o.tabs], "enum_values": [{"name": n, "synonym": s} for n, s in o.values]}


def moment(text: str) -> datetime | None:
    """ДатаИзISO: из строки берутся цифры; меньше восьми - отбора нет, невозможная дата - исключение."""
    digits = re.sub("[^0-9]", "", text)
    return datetime.strptime((digits + "0" * 14)[:14], "%Y%m%d%H%M%S") if len(digits) >= 8 else None


def reply(path: str, b: dict) -> tuple[int, Any]:
    if path == "/query":
        rows = ROWS["rows"][: min(b["limit"] or 100, 1000)]
        return 200, {"columns": ROWS["columns"], "rows": rows, "total": len(rows), "truncated": len(rows) < len(ROWS["rows"])}
    if path == "/validate-query":
        return 200, {"valid": "НетТакогоПоля" not in b["query"], "errors": ["{(1, 9)}: Поле не найдено «НетТакогоПоля»"] if "НетТакогоПоля" in b["query"] else []}
    if path == "/check-syntax":
        return 200, {"valid": False, "error": "{(1,5)}: Ожидается выражение"} if "= =" in b["code"] else {"valid": True}
    if path == "/execute":
        ok = "ВызватьИсключение" not in b["code"]
        return 200, {"success": ok, **({} if ok else {"error": "{(1)}: сбой в коде"}), "context": {"Итог": 5}, "duration_ms": 1, "messages": [{"text": "Первое"}, {"text": "Второе"}], "messages_truncated": False}
    if path == "/eval":
        if b["expression"] == "ДлинноеЗначение":
            return 200, {"success": True, "result": "значение " * 300, "type": "Строка"}
        return 200, {"success": True, "result": "" if b["expression"] == "Неопределено" else 42, "type": "Неопределено" if b["expression"] == "Неопределено" else "Число"}
    if path == "/event-log":
        try:
            since, till = moment(b.get("date_from") or ""), moment(b.get("date_to") or "")
        except ValueError as e:
            return 400, {"error": str(e)}
        rows = [r for r in LOG["rows"] if (not b.get("user") or r[2] == b["user"]) and (not b.get("event") or r[3] == b["event"])
                and (b.get("level") not in ("Ошибка", "Error") or r[1] == "Ошибка") and (not since or moment(r[0]) >= since) and (not till or moment(r[0]) <= till)]
        if b.get("metadata") and not any(o.ru == b["metadata"] for o in m.OBJECTS):
            return 400, {"error": "Объект метаданных не найден: " + b["metadata"]}
        if b.get("metadata"):  # из записей эталона с документом связано только проведение
            rows = [r for r in rows if r[3] == "_$Data$_.Post"]
        limit = b["limit"] or 100
        # модуль отбирает по подстроке уже прочитанные записи, не больше предела
        shown = [r for r in rows[:limit] if (b.get("contains") or "").lower() in r[4].lower()]
        return 200, {"columns": LOG["columns"], "rows": shown, "total": len(shown), "truncated": len(rows) > limit}
    kind = next((k for k in m.KINDS.values() if k.many == b.get("meta_type")), None)
    if path in ("/metadata-list", "/metadata-structure") and not kind:
        return 400, {"error": "Unknown metadata type: " + str(b.get("meta_type"))}
    if path == "/metadata-list":
        mask, limit = (b.get("name_mask") or "").upper(), b["limit"] or 100
        found = [{"name": o.name, "full_name": o.ru, "synonym": o.syn} for o in m.OBJECTS if o.kind == kind.en and (mask in o.name.upper() or mask in o.syn.upper())]
        return 200, {"items": found[:limit], "returned": len(found[:limit]), "truncated": len(found) > limit}
    if path == "/metadata-structure":
        o = m.BY_NAME.get((kind.en, b["name"]))
        return (200, structure(o)) if o else (404, {"error": "Metadata object not found: " + b["name"]})
    return 404, ""


class Fake1C:
    def __init__(self) -> None:
        self.log: list[dict] = []
        outer = self

        class H(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                _, mode, *rest = self.path.split("/")
                path = "/" + "/".join(rest)
                body = json.loads(raw) if raw else None
                auth = self.headers.get("Authorization") or ""
                outer.log.append({"mode": mode, "method": self.command, "path": path, "body": body, "auth": base64.b64decode(auth[6:]).decode() if auth.startswith("Basic ") else ""})
                kind, code, data = "application/json; charset=utf-8", 200, b""
                if mode == "ok":
                    code, obj = reply(path, body or {})
                    data = json.dumps(obj, ensure_ascii=False).encode() if obj != "" else b""
                elif mode[0] == "e" and mode[1:].isdigit():
                    code, kind, data = int(mode[1:]), "text/html", b"" if mode == "e404" else HTML.encode()
                elif mode == "html":
                    kind, data = "text/html", HTML.encode()
                elif mode == "cut":
                    data = json.dumps(reply(path, body or {})[1], ensure_ascii=False).encode()[:12]
                elif mode == "null":
                    data = b"null"
                elif mode == "slow":
                    time.sleep(1.5)
                try:
                    self.send_response(code)
                    self.send_header("Content-Type", kind)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                except OSError:
                    pass
            do_GET = do_POST

            def log_message(self, *_: Any) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.http.daemon_threads = True
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.http.server_port}"

    def connections(self) -> dict:
        """Реестр подключений: исправная база, база без права выполнять код и по одной на каждый сбой."""
        def conn(mode: str, **kw: Any) -> dict:
            return {"url": f"{self.url}/{mode}", "user_env": "MAP_USER", "password_env": "MAP_PASSWORD", **kw}
        return {"connections": {"ok": conn("ok", allow_execute=True), "readonly": conn("ok"), **{f: conn(f, allow_execute=True, **({"execute_timeout_ms": 700} if f == "slow" else {})) for f in FAULTS}}}

    def close(self) -> None:
        self.http.shutdown()
        self.http.server_close()
