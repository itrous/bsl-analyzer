"""Обёртка над запущенными серверами: вызовы, что при этом ушло в 1С, и запись результатов проверок."""

from __future__ import annotations

import fnmatch
import json
import re
import threading
from pathlib import Path
from typing import Any

from .fake1c import Fake1C
from .server import Server
from .units import UNITS, params_of

AREAS = {"tool": "Инструмент", "param": "Параметр", "answer": "Формирование ответа", "index": "Индекс", "contract": "Обмен с 1С", "source": "Исходный код", "rule": "Правило диагностики", "speed": "Скорость"}

# Откуда инструмент берёт данные. На карте это последняя колонка.
SOURCES = {
    "Метаданные XML": "Configuration.xml и описания объектов, прочитанные резидентной базой", "Формы и макеты": "Form.xml, Template.xml, Rights.xml, Predefined.xml, Content.xml", "Модули BSL": "Тексты модулей в резидентной базе",
    "Граф bsl-graph.db": "SQLite: методы, объекты и связи между ними", "Поиск bsl-search.db": "SQLite: полнотекстовый индекс кода", "Расширения": "Исходники из src/cfe и их перехватчики",
    "Каталог платформы": "Типы, методы и свойства платформы, встроенные в программу", "Правила диагностики": "Правила и их описания, встроенные в программу", "bsl-analyzer.toml": "Настройки проекта",
    "1С: query": "POST /query", "1С: validate-query": "POST /validate-query", "1С: check-syntax": "POST /check-syntax", "1С: execute": "POST /execute", "1С: eval": "POST /eval", "1С: event-log": "POST /event-log",
    "1С: metadata": "POST /metadata-list и /metadata-structure",
}
VOLATILE = {"build", "revision", "topology_fingerprint", "generation", "elapsed_ms", "request_id", "duration_ms", "result_id", "progress", "pass_id", "events_seen", "retry_after_ms", "schema_version", "build_version", "indexing"}
VOLATILE_RE = re.compile(r"(?:^|_)(?:ms|us|ns|millis|micros|nanos|elapsed|duration|latency|timestamp)$|^(?:elapsed|duration|latency|queued|wait)_")


# Поля о том, чего в ответе не хватило, о неточных связях и о ходе индексации: опустели или пропали - значит, теперь всего хватает
SHORTAGE = re.compile(r"(reasons?|dropped|omitted|truncated|incomplete|unavailable|unread|unsupported|degraded|stale|issues_total|budget_exhausted|budget_hint|progress|inferred)(_[a-z]+)?$")
EMPTY = " (пусто)"


def panicked(text: str) -> list[str]:
    """Строки журнала о внутреннем сбое: поток упал, а процесс мог и остаться."""
    # shortcut: 0.4.10 panics on concurrent file removal without disk_file_opener (crates/base-db/src/queries.rs:533), remove when baseline > 0.4.10
    return [x for x in re.findall(r"(?m)^.*panicked at.*(?:\n.*)?", text) if "file_text: cannot read" not in x][:2]


def same_json(a: Any, b: Any) -> bool:
    """Равенство значений JSON: bool не равен int/float."""
    if isinstance(a, bool) != isinstance(b, bool):
        return False
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(same_json(a[k], b[k]) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(same_json(x, y) for x, y in zip(a, b))
    return a == b


def clean(x: Any) -> Any:
    """Ответ без номеров сборок, поколений, времени и хода индексации."""
    if isinstance(x, dict):
        return {k: clean(v) for k, v in x.items() if k not in VOLATILE and not VOLATILE_RE.search(k)}
    return [clean(v) for v in x] if isinstance(x, list) else x


def fields(o: Any, at: str = "") -> set[str]:
    """Пути полей JSON: nodes[].id. Ключ, который сам данные (имя объекта или параметра), записан как «*».

    Непустой список отмечен как nodes[]: список, который опустел везде, - такая же пропажа, как пропавшее поле. У пустого поля стоит отметка «пусто». `root_id: ""` не пустое: это корень базовой конфигурации."""
    if isinstance(o, list):
        return {p for v in o for p in fields(v, at + "[]")} | ({at + "[]"} if o and at else set())
    out: set[str] = set()
    if isinstance(o, dict):
        for k, v in o.items():
            p = (at + "." if at else "") + (k if re.fullmatch(r"[a-z_][a-z0-9_]*", k) else "*")
            out |= {p + EMPTY if v in (None, "", [], {}) and (k, v) != ("root_id", "") else p} | fields(v, p)
    return out


class Answer:
    def __init__(self, stand: str, unit: str, args: Any, raw: dict[str, Any], seen: list[dict]):
        self.stand, self.tool, self.args, self.kind, self.text, self.sc, self.ms, self.seen = stand, unit, args, raw["kind"], raw["text"], raw["sc"], raw["ms"], seen
        self.judged = False  # строки ответа сверила своя проверка, см. rows.strict

    @property
    def ok(self) -> bool:
        return self.kind == "ok"

    @property
    def data(self) -> dict:
        """Структурированный ответ, а если его нет — JSON из текста."""
        if isinstance(self.sc, dict):
            return self.sc
        try:
            d = json.loads(self.text)
            return d if isinstance(d, dict) else {}
        except ValueError:
            return {}

    @property
    def result(self) -> dict:
        r = self.data.get("result")
        return r if isinstance(r, dict) else self.data

    @property
    def body(self) -> Any:
        """Тело последнего запроса, ушедшего в 1С."""
        return self.seen[-1]["body"] if self.seen else None

    @property
    def soft(self) -> str:
        """Код отказа внутри успешного ответа: not_found, bad_id, unknown_root…"""
        r = self.result
        e = r.get("error") or r.get("outcome") or r.get("status") or ""
        return e if isinstance(e, str) and re.fullmatch(r"[a-z_]+", e) and e not in ("ok", "resolved", "ready", "valid", "partial") else ""

    def full(self) -> str:
        return self.text + ("\n" + json.dumps(self.sc, ensure_ascii=False, sort_keys=True) if self.sc is not None else "")

    def shape(self) -> list[str] | None:
        """Из чего состоит удачный ответ: поля JSON, а в тексте заголовки разделов и столбцы таблиц."""
        if not self.ok or self.soft or self.data.get("truncated") and self.data.get("object", self) is None:  # не поместилось ничего
            return None
        out = fields(self.data)
        if self.text.lstrip()[:1] != "{":
            text = re.sub(r"^```.*?^```", "", self.text, flags=re.S | re.M)
            heads = [t.strip() for t in re.findall(r"^#{2,6} ([^`\n:(]+)(?:\([^`\n]*\))?$", text, re.M)]
            out |= {"раздел «*»" if re.search(r"\w\.\S", t) else f"раздел «{t}»" for t in heads}
            for row in re.findall(r"^\|(.+)\|\n\|[ :|-]+\|$", text, re.M):
                out |= {f"столбец «{t.strip()}»" for t in row.split("|")}
            # и само содержимое: заголовки на месте, а под ними пусто
            out |= {name for name, found in (("строки таблиц", r"^\|[ :|-]+\|\n\|"), ("пункты списков", r"^\s*- \S"), ("текст после первой строки", r"\A\s*\S.*\n\s*\S")) if re.search(found, text, re.M)}
        return sorted(out)

    def norm(self) -> str:
        """Ответ без времени, номеров сборок и временных путей."""
        t = self.text if not self.data or self.text.lstrip()[:1] != "{" else json.dumps(clean(self.data), ensure_ascii=False, sort_keys=True)
        t = re.sub(r"(?m)^\s*Indexing \w+: .*\n?", "", t)
        t = re.sub(r"[^\s`\"]*bslmap-[a-z0-9_]+[\\/]+(\w+)", r"<\1>", t)
        return re.sub(r"http://127\.0\.0\.1:\d+", "http://127.0.0.1", t)

    def short(self, limit: int = 900) -> str:
        t = {"refusal": "[отказ] ", "protocol": "[ошибка протокола] ", "dead": "[сервер упал] ", "timeout": "[нет ответа] "}.get(self.kind, "") + (self.text or "пустой ответ")
        t = re.sub(r"[^\s`\"]*bslmap-[a-z0-9_]+[\\/]+(\w+)", r"<\1>", t)
        return t if len(t) <= limit else t[:limit] + f" … (всего {len(t)} знаков)"

    def refuses(self, *words: str) -> bool:
        """Отказ или ошибка протокола, где есть одно из слов."""
        return self.kind in ("refusal", "protocol") and (not words or any(w.lower() in self.text.lower() for w in words))


class Lab:
    def __init__(self, fake: Fake1C | None, known: list[dict[str, Any]]):
        self.fake, self.known = fake, known
        self.stands: dict[str, Server] = {}
        self.schema: dict[str, dict] = {}
        self.served: dict[str, dict] = {}
        self.tools: dict[str, dict[str, dict]] = {}  # стенд → его tools/list: у справки свои схемы
        self.facts: dict[str, bool] = {}
        self.cli_contract: dict = {}
        self.checks: list[dict[str, Any]] = []
        self.calls: dict[str, Answer] = {}
        self.seen: list[Answer] = []  # перезаписанные again=True и пачки parallel для проверки утечек и таймаутов
        self.snap: dict[str, dict[str, Any]] = {}
        self.locks: dict[str, threading.Lock] = {}
        self.lock = threading.Lock()
        self.base = threading.Lock()  # журнал поддельной базы общий: стенды live и faults обращаются к ней по очереди
        self.fallen: list[str] = []
        self.panics: dict[str, list[str]] = {}
        self._closed = False

    def child(self) -> "Lab":
        """Серверы на время одной проверки. Если такой сервер завершится сам или не ответит на последний вызов, это увидит server.alive."""
        own = Lab(None, [])
        own.fallen, own.panics, own.seen = self.fallen, self.panics, self.seen
        return own

    def start(self, name: str, binary: Path, args: list[str], ws: Path, env: dict[str, str] | None = None) -> Server:
        sv = Server(binary, args, ws / ("home_" + name), env)
        with self.lock:
            self.stands[name], self.locks[name] = sv, self.base if name in ("live", "faults") else threading.Lock()
        return sv

    def learn(self, stand: str) -> None:
        """Схема инструментов стенда, разложенная по действиям."""
        for t in self.stands[stand].tools():
            self.served.setdefault(t["name"], t)
            self.tools.setdefault(stand, {})[t["name"]] = t
            for unit, sch in params_of(t).items():
                self.schema.setdefault(unit, sch)

    def has(self, unit: str, param: str | None = None) -> bool:
        return unit in self.schema and (param is None or param in self.params(unit))

    def params(self, unit: str) -> dict[str, Any]:
        return self.schema[unit]["params"]

    def required(self, unit: str) -> list[str]:
        return self.schema[unit]["required"]

    def call(self, stand: str, unit: str, args: Any = None, keep: bool = False, again: bool = False, timeout: float = 30) -> Answer:
        """Вызов на стенде. Одинаковые вызовы повторно не выполняются, если не просить again. keep: опорный вызов, на карте видно, как изменился его текст."""
        tool, action = UNITS.get(unit, (unit, None))
        sent = args if action is None or args is None else {"action": action, **args}
        key = f"{stand}: {unit} {json.dumps(args, ensure_ascii=False, sort_keys=True)}"
        with self.locks[stand]:
            with self.lock:
                cached = None if again else self.calls.get(key)
            if cached is not None:
                if keep and "answer" not in self.snap.get(key, {}):  # первым этот вызов сделала проверка, которой текст не нужен
                    self.save(key, cached, unit, keep)
                return cached
            start = len(self.fake.log) if self.fake else 0
            raw = self.stands[stand].call(tool, sent, timeout)
            seen = self.fake.log[start:] if self.fake and stand in ("live", "faults") else []
            a = Answer(stand, unit, sent, raw, seen)
            with self.lock:
                if key in self.calls:
                    self.seen.append(self.calls[key])
                self.calls[key] = a
        self.save(key, a, unit, keep)
        return a

    def save(self, key: str, a: Answer, unit: str, keep: bool) -> None:
        """Запомнить ответ для сравнения с другой версией: поля каждого удачного, а текст - только у опорного вызова."""
        if a.kind != "timeout":
            snap = {"tool": unit, "args": a.args, "stand": a.stand, **({"answer": a.norm()[:6000]} if keep else {}), "fields": a.shape()}
            with self.lock:
                if keep or snap["fields"] is not None and key not in self.snap:
                    self.snap[key] = snap

    def add(self, cid: str, title: str, ok: bool | None, *, tool: str | None = None, param: str | None = None, area: str = "answer", sev: str = "major",
            cause: str = "", call: Any = None, expected: str = "", actual: str = "", note: str = "", table: str | None = None, lang: str | None = None, at: str | None = None, crash: bool = False) -> bool | None:
        rec: dict[str, Any] = {"id": cid, "title": title, "status": "skip" if ok is None else "pass" if ok else "fail", "tool": tool, "param": param, "area": area, "sev": sev, "cause": cause or cid}
        for k, v in (("table", table), ("lang", lang), ("at", at), ("note", note)):
            if v:
                rec[k] = v
        if crash and ok is False:  # упал процесс самой проверки: удачный повтор этого не отменяет
            rec["crash"] = True
        if isinstance(call, Answer):
            rec["call"] = {"tool": UNITS.get(call.tool, (call.tool, None))[0], "args": call.args}
            rec["stand"] = call.stand
            if call.seen:
                r = call.seen[-1]
                rec["sent"] = f"{r['method']} {r['path']}" + (" " + json.dumps(r["body"], ensure_ascii=False) if r["body"] is not None else "")
            actual = actual or call.short()
        elif call:
            rec["call"] = call
        if ok is not True:
            if cause == "server-down" and len(actual) > 1800:  # причина падения - в последних строках журнала
                actual = actual[:200] + "\n…\n" + actual[-1590:]
            rec["expected"], rec["actual"] = expected, actual[:1800]
            for k in self.known:
                if (rec["cause"] in k.get("causes", ()) or any(fnmatch.fnmatchcase(cid, p) for p in k.get("checks", ()))) and re.search(k.get("actual", ""), actual, re.S):
                    rec["known"] = {"url": k["url"], "title": k["title"]}
                    break
        elif expected:
            rec["expected"] = expected
        with self.lock:
            self.checks.append(rec)
        return ok

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            self.seen.extend(self.calls.values())
        for sv in self.stands.values():
            if not sv.closed and (sv.late or not sv.alive):
                self.fallen.append(f"{sv.home.name}: {'нет ответа на последний вызов. ' if sv.late else ''}{sv.tail()}")
            sv.close()
            if found := panicked(sv.tail(200000)):
                self.panics[sv.home.parent.name + "/" + sv.home.name] = found
