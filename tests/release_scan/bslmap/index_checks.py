"""Индекс: правки на ходу против построения с нуля, повторный запуск, повреждённый кэш, второй процесс, протокол."""

from __future__ import annotations

import json
import re
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from . import model as m, rows, stands
from .checks import guard
from .effects import PRICE
from .lab import Answer, Lab, clean, panicked
from .server import Down, Server, crashed, ready

G, S = "Граф bsl-graph.db", "Поиск bsl-search.db"
WAIT = 20.0  # сколько ждать верного ответа от сервера, который не сообщает, что ещё занят
LIMIT = 120.0  # сколько ждать занятого, на все правки вместе: на загруженной машине индекс строится долго
MOD = "CommonModules/{0}/Ext/Module.bsl"
# Одинаковые вопросы серверу, который видел правки, и серверу с чистым кэшем.
PROBES: list[tuple[str, dict[str, Any], str, str]] = [
    ("graph callers", {"id": PRICE, "max_nodes": 500}, G, "вызовы Пересчитать"), ("graph callers", {"id": "method/common/Цены/Курс", "max_nodes": 500}, G, "вызовы Курс"),
    ("graph callers", {"id": "method/common/ОбщегоНазначения/ПриЗаписиСправочника"}, G, "подписки"), ("graph neighbors", {"id": "mdo/Catalog/Номенклатура", "dir": "both", "max_nodes": 500}, G, "связи справочника"),
    ("graph overview", {"top": 500}, G, "сводка графа"), ("graph resolve", {"query": "Скидка", "top": 100}, G, "словарь Скидка"), ("graph resolve", {"query": "Пересчитать", "top": 100}, G, "словарь Пересчитать"),
    ("search search_code", {"query": "Скидка", "limit": 50}, S, "поиск Скидка"), ("search search_code", {"query": "Пересчитать", "limit": 50}, S, "поиск Пересчитать"), ("search search_code", {"query": "Цена", "limit": 50}, S, "поиск части слова"),
    ("graph callers", {"id": "method/manager/Catalog/Договоры/Подобрать"}, G, "вызовы Подобрать"), ("metadata tree", {}, "Метаданные XML", "дерево метаданных"), ("metadata object", {"object_type": "Справочник", "object_name": "Договоры", "max_output_tokens": 50000}, "Метаданные XML", "карточка объекта"),
    ("symbol_info", {"symbol": "Скидки.Скидка"}, "Модули BSL", "символ Скидка"), ("references", {"symbol": "Цены.Пересчитать", "limit": 500}, "Модули BSL", "ссылки"), ("diagnostics workspace", {}, "Правила диагностики", "сводка диагностик"),
]


# Что сверяется у двух серверов. Нового поля здесь нет: в нём может быть время ответа, а оно каждый раз другое
KNOWN = set("action aggregates anchor area attributes baseline budget_exhausted budget_hint by_kind by_provenance candidates chart client_to_server_edges completeness confidence connection connectors_dropped container definition definitions "
            "degraded doc dropped dropped_count edge_provenance edges error files files_scanned files_swept files_total form_attributes form_items forms freshness graph_id hint histogram_truncated hits id in_total kind lookup mdos members "
            "metadata_incomplete_reasons metadata_issues_total methods modules name narrowing_comparable nodes object out_total outcome previews_omitted query query_schema_readiness references resolved result return_type returned root shown "
            "signature source source_roots status symbol tabular_sections top_by_centrality total total_exact total_is_lower_bound truncated usages".split())


def order(x: Any) -> Any:
    """Списки в одном порядке, без служебных полей."""
    if isinstance(x, dict):
        return {k: order(v) for k, v in x.items() if k not in ("rank", "drift_watch", "reload", "stale", "elapsed_ms", "events_seen", "providers", "indexing")}
    if isinstance(x, list):
        return sorted((order(v) for v in x), key=lambda v: json.dumps(v, ensure_ascii=False, sort_keys=True))
    return x


def norm(a: Answer) -> str:
    """Ответ без порядка: одинаковые наборы связей и кандидатов считаются равными."""
    def known(x: dict) -> dict:
        return {k: known(v) if k in ("result", "freshness") and isinstance(v, dict) else v for k, v in x.items() if k in KNOWN}
    if not a.data:
        return a.norm()
    root = r"[^\s`\"]*bslmap-[a-z0-9_]+[\\/]+\w+"
    return re.sub(root, "<проект>", json.dumps(order(known(clean(a.data))), ensure_ascii=False, sort_keys=True))


class Case:
    """Одна правка проекта: что меняем и какой ответ должен появиться."""

    def __init__(self, key: str, title: str, files: dict[str, str | None], see: tuple[str, dict, str]):
        self.key, self.title, self.files, self.see = key, title, files, see


def cases(files: dict[str, str]) -> list[Case]:
    conf, sub = files["Configuration.xml"], files["EventSubscriptions/ПриЗаписиВладельца.xml"]
    new = m.object_files(m.common_module("Скидки", "Функция Скидка(Сумма) Экспорт\n\tВозврат Цены.Курс(\"USD\");\nКонецФункции\n"))
    contract = files["Catalogs/Договоры.xml"]
    return [
        Case("edit", "изменён текст метода", {MOD.format("Запуск"): files[MOD.format("Запуск")] + "\nПроцедура НовыйВызов() Экспорт\n\tЦены.Пересчитать();\nКонецПроцедуры\n"}, ("graph callers", {"id": PRICE, "max_nodes": 500}, "НовыйВызов")),
        Case("remove_call", "удалён вызов", {MOD.format("Запуск"): files[MOD.format("Запуск")].replace("\tЦены.Пересчитать();\nКонецПроцедуры\n\nПроцедура ДваРаза", "КонецПроцедуры\n\nПроцедура ДваРаза")}, ("graph callers", {"id": PRICE, "max_nodes": 500}, "!Запуск/Прямо")),
        Case("new_module", "добавлен общий модуль", {**new, "Configuration.xml": conf.replace("<CommonModule>Цены</CommonModule>", "<CommonModule>Цены</CommonModule><CommonModule>Скидки</CommonModule>")}, ("symbol_info", {"symbol": "Скидки.Скидка"}, '"status": "ok"')),
        Case("rename", "метод переименован", {MOD.format("Цены"): files[MOD.format("Цены")].replace("Пересчитать(", "ПересчитатьВсе(")}, ("graph resolve", {"query": "ПересчитатьВсе"}, "module_method")),
        Case("delete", "модуль удалён", {MOD.format("Длинный"): None, "CommonModules/Длинный.xml": None, "Configuration.xml": conf.replace("<CommonModule>Длинный</CommonModule>", "")}, ("symbol_info", {"symbol": "Длинный.ЗаполнитьТаблицу"}, '"status": "not_found"')),
        Case("metadata", "справочнику добавлен реквизит", {"Catalogs/Договоры.xml": contract.replace("<ChildObjects>", "<ChildObjects>" + m.child("Attribute", "НовыйРеквизит", "inc", m.typ(m.STR)), 1)}, ("metadata object", {"object_type": "Справочник", "object_name": "Договоры", "max_output_tokens": 50000}, "НовыйРеквизит")),
        Case("subscription", "подписке добавлен источник", {"EventSubscriptions/ПриЗаписиВладельца.xml": sub.replace("ПриЗаписиСправочника", "ОбщийМодуль")}, ("graph callers", {"id": "method/common/ОбщегоНазначения/ОбщийМодуль"}, "ПриЗаписиВладельца")),
        Case("manager_module", "справочнику добавлен модуль менеджера", {"Catalogs/Договоры/Ext/ManagerModule.bsl": "Процедура Подобрать() Экспорт\nКонецПроцедуры\n"}, ("graph callers", {"id": "method/manager/Catalog/Договоры/Подобрать"}, "МенеджерСправочника")),
        Case("xml_twice", "XML сохранён дважды без изменений", {"Catalogs/Склады.xml": files["Catalogs/Склады.xml"] + "\n"}, ("graph overview", {"top": 500}, "nodes")),
    ]


def seen(a: Answer, want: str) -> bool:
    if not a.ok:
        return False
    text = json.dumps(a.sc, ensure_ascii=False) if a.sc is not None else a.text
    if want[:1] == "!":
        if a.sc is not None:
            raw: Any = a.sc
        else:
            try:
                raw = json.loads(a.text)
            except ValueError:
                raw = a.text.strip()
        body = raw.get("result") if isinstance(raw, dict) and "result" in raw else raw
        return not a.soft and bool(body) and want[1:] not in text
    return want in text


def busy(a: Answer) -> bool:
    """Сервер сам пишет, что индекс ещё строится или догоняет правку."""
    return any(w in a.full() for w in ("index_building", "graph_busy", "still indexing", '"reload": "running"', '"status": "loading"', '"state": "loading"', '"stale": true'))


def settle(lab: Lab, unit: str, args: dict[str, Any], done: Any, until: float) -> tuple[Answer, float | None]:
    """Повторяет вызов, пока ответ не станет верным. Второе значение - сколько ждали, None - не дождались.
    Срок until общий: если индекс застрял насовсем, каждая правка не ждёт его заново."""
    start = calm = time.monotonic()
    while True:
        a, status = lab.call("dump", unit, args, again=True), lab.call("dump", "graph status", {}, again=True)
        now = time.monotonic()
        if busy(a) or busy(status):
            calm = now
        elif done(a):
            return a, round(now - start, 1)
        if now - calm > WAIT or now > max(until, start + WAIT) or a.kind == "dead":
            return a, None
        time.sleep(0.2)


def incremental(lab: Lab, binary: Path, ws: Path) -> None:
    """Каждая правка на своём проекте: ответ после правки обязан совпасть с построением с нуля."""
    files, until = m.dump_files(), time.monotonic() + LIMIT
    with ThreadPoolExecutor(4) as pool:
        for job in [pool.submit(guard, lab, one_case, binary, ws, files, c, until) for c in cases(files)]:
            job.result()


def one_case(lab: Lab, binary: Path, ws: Path, files: dict[str, str], c: Case, until: float) -> None:
    root = stands.project(ws / f"inc_{c.key}", files)
    own = lab.child()
    try:
        ready(own.start("dump", binary, stands.workspace(root, ws / f"cache_inc_{c.key}"), ws / f"inc_{c.key}_h"))
        own.call("dump", "graph resolve", {"query": "Пересчитать"})
        for _ in range(2 if c.key == "xml_twice" else 1):
            for rel, text in c.files.items():
                p = root / stands.SRC / rel
                if text is None:
                    p.unlink()
                else:
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_bytes(text.encode("utf-8"))
            time.sleep(0.6 if c.key == "xml_twice" else 0)
        unit, args, want = c.see
        a, took = settle(own, unit, args, lambda x: seen(x, want), until)
        kw: dict[str, Any] = {"area": "index", "cause": "incremental-late"}
        lab.add(f"incremental.{c.key}.seen", f"После правки: {c.title}", took is not None, tool=unit, table=G, call={"tool": unit, "args": args}, expected=f"ответ обновился за {WAIT:.0f} с", actual=a.short(), **kw)
        time.sleep(0.4)
        clean = lab.child()
        try:
            ready(clean.start("dump", binary, stands.workspace(root, ws / f"cache_cln_{c.key}"), ws / f"cln_{c.key}_h"))
            fresh = [clean.call("dump", unit, args) for unit, args, _, title in PROBES]
            world = rows.World(("", {k: v for k, v in {**files, **c.files}.items() if v is not None}))  # оба ответа даёт одна программа: общую ошибку покажет только эталон
            bad = [f"{a.tool}: {w}" for a in fresh if not busy(a) for w in rows.wrong(a, world)]
            lab.add(f"incremental.{c.key}.строки", f"{c.title}: при построении с нуля лишних строк нет", not bad, area="index", table=G, cause="rows", expected="каждая строка из проекта, одна и заполнена", actual="\n".join(bad[:12]))
            want_all = {title: norm(a) for a, (_, _, _, title) in zip(fresh, PROBES)}
            got_all: dict[str, str] = {}
            left, end = PROBES, time.monotonic() + 5  # сервер может ещё догонять правку, окно общее на все вопросы
            while left:
                late = False
                for unit, args, _, title in left:
                    a = own.call("dump", unit, args, again=True)
                    got_all[title] = norm(a)
                    late = late or busy(a)
                left = [p for p in left if got_all[p[3]] != want_all[p[3]]]
                if time.monotonic() > end and not (late and took is not None and time.monotonic() < min(end + 60, until)):
                    break
                time.sleep(0.25 if left else 0)
            for unit, args, table, title in PROBES:
                same = got_all[title] == want_all[title]
                lab.add(f"incremental.{c.key}.{unit}.{title}", f"{c.title}: {title} - как при построении с нуля", same, tool=unit, area="index", table=table, cause="incremental-differs", call={"tool": unit, "args": args}, expected="тот же ответ, что у сервера с чистым кэшем",
                        actual="" if same else first_diff(want_all[title], got_all[title]))
        finally:
            clean.close()
    finally:
        own.close()


def first_diff(want: str, got: str, one: str = "с нуля", two: str = "после правки") -> str:
    i = next((n for n, (x, y) in enumerate(zip(want, got)) if x != y), min(len(want), len(got)))
    return f"{one}: …{want[max(0, i - 160):i + 300]}…\n\n{two}: …{got[max(0, i - 160):i + 300]}…"


def restart(lab: Lab, binary: Path, ws: Path) -> None:
    """Повторный запуск с готовым кэшем, повреждённые файлы кэша и второй процесс на том же кэше."""
    root = stands.project(ws / "restart")
    good = ws / "cache_restart"
    ask = [("search search_code", {"query": "ОкруглитьСумму"}), ("graph callers", {"id": PRICE}), ("metadata tree", {}), ("symbol_info", {"symbol": "Цены.Пересчитать"})]

    opened: list[Lab] = []

    def answers(cache: Path, home: str, limit: float, own: Lab) -> tuple[Lab, list[Answer]]:
        x = own
        opened.append(x)
        ready(x.start("dump", binary, stands.workspace(root, cache), ws / home), limit)
        return x, [x.call("dump", u, a) for u, a in ask]

    def differs(x: Lab, got: list[Answer], want: list[Answer]) -> tuple[Answer, str] | None:
        """Первый ответ, который так и не совпал. Сразу после запуска сервер ещё пишет, что индекс неполон."""
        end = time.monotonic() + 10
        while True:
            bad = [n for n, (a, b) in enumerate(zip(got, want)) if norm(a) != norm(b)]
            if not bad:
                return None
            if time.monotonic() > end or not x.stands["dump"].alive:
                return got[bad[0]], first_diff(norm(want[bad[0]]), norm(got[bad[0]]))
            time.sleep(0.5)
            got = [x.call("dump", u, a, again=True) for u, a in ask]
    try:
        first, want = answers(good, "r0", 90, lab.child())
        sv = first.stands["dump"]
        gone = not sv.alive or sv.late  # закрываем сами, поэтому и падение отмечаем сами: Lab.close его уже не увидит
        code = sv.close()
        if gone:
            lab.fallen.append(f"первый запуск на пустом кэше: {sv.tail()}")
        lab.add("server.exit", "Клиент закрыл ввод: сервер завершается с кодом 0", code == 0, crash=crashed(code), area="tool", cause="server-down", expected="код 0", actual=f"код {code}")
        warm, got = answers(good, "r1", 90, lab.child())
        bad = differs(warm, got, want)
        lies = [f"{a.tool}: {w}" for a in want if not busy(a) for w in rows.wrong(a, rows.worlds()["dump"])]
        lab.add("restart.rows", "Первый запуск: лишних строк нет", not lies, area="index", table=G, cause="rows", expected="каждая строка из проекта, одна и заполнена", actual="\n".join(lies[:12]))
        lab.add("restart.same", "Повторный запуск с готовым кэшем: те же ответы", not bad, area="index", table=G, cause="restart-differs", call=bad and bad[0], expected="ответы совпадают с первым запуском", actual=bad[1] if bad else "")
        try:
            two, second = answers(good, "r2", 3, Lab(None, []))  # сам он готов не будет: кэш занят
        except Down as exc:
            lab.add("second.graph", "Второй процесс на том же кэше: граф называет причину", False, crash=True, tool="graph callers", area="index", table=G, cause="second-process", expected="ответ либо отказ, где названы причина и --cache-dir", actual=str(exc))
            lab.add("second.search", "Второй процесс на том же кэше: поиск называет причину", False, crash=True, tool="search search_code", area="index", table=S, cause="search-stuck", expected="находки либо причина: кэш занят другим процессом", actual=str(exc))
        else:
            s, g = second[0], second[1]
            dead = not two.stands["dump"].alive  # этот сервер и серверы на испорченном кэше свои у проверки, прогон с ними не обрывается
            lab.add("second.graph", "Второй процесс на том же кэше: граф называет причину", not dead and (g.ok and not g.soft or g.refuses("cache-dir", "--cache-dir")), crash=dead, tool="graph callers", area="index", table=G, cause="second-process", call=g, expected="ответ либо отказ, где названы причина и --cache-dir")
            lab.add("second.search", "Второй процесс на том же кэше: поиск называет причину", (s.ok and s.data.get("total")) or "cache" in s.full(), tool="search search_code", area="index", table=S, cause="search-stuck", call=s, expected="находки либо причина: кэш занят другим процессом")
            two.close()
        warm.close()
        # Портим сами файлы, а не копию кэша: копия теряет права доступа, и сервер её отвергает.
        whole = {p: p.read_bytes() for p in good.rglob("*.db")}
        damages = (("обрезан", lambda d: d[: len(d) // 2]), ("заменён мусором", lambda d: b"garbage!" * 200), ("пуст", lambda d: b""))
        for name, table, cause in (("bsl-graph.db", G, "cache-broken"), ("bsl-search.db", S, "search-stuck")):
            for n, (how, make) in enumerate(damages):
                for p in good.rglob("*.db*"):
                    p.unlink()
                for p, data in whole.items():
                    p.write_bytes(make(data) if p.name == name else data)
                try:
                    x, got = answers(good, f"r_{name[4:-3]}{n}", 60, Lab(None, []))
                except Down as exc:
                    lab.add(f"cache.{name}.{how}", f"Файл {name} {how}: ответы прежние", False, crash=True, tool=ask[0][0], area="index", table=table, cause=cause, expected="сервер перестраивает файл или называет причину и что делать", actual=str(exc))
                    continue
                bad = differs(x, got, want)
                dead = not x.stands["dump"].alive
                lab.add(f"cache.{name}.{how}", f"Файл {name} {how}: ответы прежние", not bad and not dead, crash=dead, tool=bad[0].tool if bad else ask[0][0], area="index", table=table, cause=cause, call=bad[0] if bad else got[0],
                        expected="сервер перестраивает файл или называет причину и что делать", actual=f"{bad[0].short(500)}\n\n{bad[1]}" if bad else "")
                x.close()
    finally:
        for x in opened:
            x.close()


def startup_edit(lab: Lab, binary: Path, ws: Path) -> None:
    """Файл сохраняют, пока сервер запускается."""
    files = m.dump_files()
    root = stands.project(ws / "startup", files, more={f"{stands.SRC}/CommonModules/Ф{i}/Ext/Module.bsl": f"Процедура Ф{i}() Экспорт\n" + "\tА = 1;\n" * 200 + "КонецПроцедуры\n" for i in range(500)})
    p = root / stands.SRC / MOD.format("Цены")
    stop = threading.Event()

    def edit() -> None:
        n = 0
        while not stop.wait(0.05):
            n += 1
            p.write_bytes((files[MOD.format("Цены")] + f"\n// {n}\n").encode("utf-8"))
    x = lab.child()
    th = threading.Thread(target=edit)
    th.start()
    try:
        sv = x.start("dump", binary, stands.workspace(root, ws / "cache_startup"), ws / "startup_home")
        time.sleep(1.5)
        stop.set()
        th.join()
        p.write_bytes((files[MOD.format("Цены")] + "\nПроцедура ПоследняяПравка() Экспорт\nКонецПроцедуры\n").encode("utf-8"))
        t = ready(sv, 180)
        lab.add("startup.edit", "Правки во время запуска не мешают построить индекс", t is not None, area="index", table=G, cause="incremental-late", expected="готов не позже 180 с", actual=json.dumps(sv.call("graph", {"action": "status"})["sc"], ensure_ascii=False))
        a, took = settle(x, "graph node", {"id": "method/common/Цены/ПоследняяПравка"}, lambda r: r.ok and not r.soft, time.monotonic() + LIMIT)
        lab.add("startup.last", "Последняя правка попала в граф", took is not None, tool="graph node", area="index", table=G, cause="incremental-late", call=a, expected="метод ПоследняяПравка")
    finally:
        stop.set()
        th.join()
        x.close()


def protocol(lab: Lab) -> None:
    junk = {n: sv.junk for n, sv in lab.stands.items() if sv.junk}
    lab.add("server.stdout", "В stdout только сообщения протокола", not junk, area="tool", cause="stdout-junk", expected="каждая строка - JSON-RPC", actual=str(junk)[:600])
    if time.monotonic() > Server.until and not lab.fallen:  # каждый ответ уложился в свой срок, а прогон нет
        lab.fallen.append("время прогона вышло, программа отвечает слишком долго")
    dead = [n for n, sv in lab.stands.items() if not sv.alive]
    lab.add("server.alive", "Все серверы пережили проверки", not dead and not lab.fallen, area="tool", sev="crit", cause="server-down", expected="процессы работают",
            actual="завершились: " + "\n".join([*(f"{n}: {lab.stands[n].tail()}" for n in dead), *lab.fallen]))
    panics = {n: panicked((sv.home / "stderr.txt").read_text(encoding="utf-8", errors="replace")) for n, sv in lab.stands.items()}
    panics = {k: v for k, v in {**panics, **lab.panics}.items() if v}  # второе - LSP, HTTP и временные серверы
    lab.add("server.panics", "В журнале нет внутренних сбоев", not panics, area="tool", cause="server-down", expected="нет строк panicked", actual=str(panics)[:900])
    slow = sorted(((a.ms, a) for a in lab.calls.values() if a.kind != "timeout"), key=lambda x: -x[0])
    late = [a for a in lab.calls.values() if a.kind == "timeout"]
    lab.add("server.timeouts", "Каждый вызов получил ответ", not late, area="tool", sev="crit", cause="server-down", call=late[0] if late else None, expected="ответ за 30 с")
    missing = [a for ms, a in slow if ms > 200 and ("не найден" in a.text or "not_found" in a.text)]
    lab.add("speed.missing", "Ответ «нет такого» приходит сразу", len(missing) < 3, area="speed", sev="minor", cause="slow-miss", tool=missing[0].tool if missing else None, call=missing[0] if missing else None, expected="как у найденного объекта, миллисекунды", actual="; ".join(f"{a.tool} {a.ms} мс" for a in missing[:6]))
