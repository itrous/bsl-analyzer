#!/usr/bin/env python3
"""Карта bsl-analyzer: что отвалилось в инструментах MCP, параметрах, ответах, индексе и правилах.

  python scan.py                                   последний выпуск против предыдущего
  python scan.py --release 0.4.10 --baseline 0.4.8
  python scan.py --binary ./bsl-analyzer-app --source .

Код возврата: 0 - ничего не отвалилось, 1 - отвалилось, 2 - сервер упал,
3 - ничего не отвалилось, но проверено не всё (например, не скачался прошлый выпуск или не прошла самопроверка), 4 - сбой сканера.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import sys
import tempfile
import time
import traceback
import urllib.error
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

if sys.version_info < (3, 9):
    sys.exit("Нужен Python 3.9 или новее.")

from bslmap import checks, contract, debugger, http_checks, index_checks, lsp, release, report, rows, rules, selftest, stands, static_rust
from bslmap.fake1c import Fake1C
from bslmap.lab import Lab
from bslmap.server import Server, remove

HERE = Path(__file__).resolve().parent
LIMIT = 540 if os.environ.get("GITHUB_ACTIONS") else 1800  # секунд на прогон. Задача в GitHub Actions живёт 30 минут, а прогонов до трёх


def known() -> list[dict]:
    return json.loads((HERE / "known_issues.json").read_text(encoding="utf-8"))


def accepted() -> list[dict]:
    """Намеренные изменения. Запись действует, пока сравниваем с версией baseline, потом её можно удалить."""
    out = json.loads((HERE / "accepted_changes.json").read_text(encoding="utf-8"))
    for n, e in enumerate(out, 1):
        if not all(isinstance(e.get(k), str) and e[k].strip() for k in ("id", "baseline", "reason")):
            raise SystemExit(f"accepted_changes.json, запись {n}: нужны id, baseline и reason")
    return out


def scan(binary: Path, source: Path | None, version: str, keep: bool) -> dict:
    started = time.monotonic()
    Server.until = started + LIMIT
    ws = Path(tempfile.mkdtemp(prefix="bslmap-")).resolve()
    line, ver_down = release.binary_version_info(binary)
    print(f"Проверяю {line} ({binary})", flush=True)
    fake = Fake1C()
    lab = Lab(fake, known())
    static: dict = {"tools": {}}
    if ver_down:
        lab.fallen.append(f"--version: {line}")
    lab.add("cli.version", "Программа называет свою версию", bool(re.match(r"bsl-analyzer\S* \d+\.\d+\.\d+", line)), crash=ver_down, tool="cli version", area="tool", cause="cli", expected="bsl-analyzer X.Y.Z и код 0", actual=line)
    try:
        try:
            stands.build(lab, binary, ws, fake)
        except Exception as exc:  # noqa: BLE001 - не запустился или прислал ответ не той формы
            lab.add("server.start", "Сервер запускается", False, area="tool", sev="crit", cause="server-down", expected="процесс отвечает на initialize", actual=f"{type(exc).__name__}: {exc}")
            return report.build(lab, static, version, line, time.monotonic() - started)
        lab.add("server.start", "Сервер запускается", bool(lab.schema), area="tool", sev="crit", cause="server-down", expected="список инструментов в ответе tools/list", actual="\n".join(f"{n}: {s.tail(400)}" for n, s in lab.stands.items())[:1500])
        if not lab.schema:
            return report.build(lab, static, version, line, time.monotonic() - started)
        if source:
            checks.guard(lab, lambda _: lab.facts.update(static_rust.facts(source)), area="source")
        with ThreadPoolExecutor(8) as pool:
            jobs = [pool.submit(checks.guard, lab, f, binary, ws) for f in (index_checks.incremental, index_checks.restart, index_checks.startup_edit, rules.run, rules.commands, lsp.run, http_checks.run, debugger.run)]
            checks.run(lab)
            for j in jobs:
                j.result()
        checks.guard(lab, contract.numbers)
        checks.guard(lab, checks.unchecked)
        checks.guard(lab, rows.sweep)
        checks.guard(lab, rows.across)
        checks.guard(lab, contract.parallel)
        checks.guard(lab, selftest.run, binary, ws)
        checks.guard(lab, contract.promises)
        if source:
            checks.guard(lab, lambda _: static.update(static_rust.run(lab, source)), area="source")
        checks.guard(lab, index_checks.protocol)
        return report.build(lab, static, version, line, time.monotonic() - started)
    finally:
        lab.close()
        fake.close()
        if keep:
            print(f"Временная папка сохранена: {ws}")
        else:
            remove(ws)


def by_version(version: str, args: argparse.Namespace) -> dict:
    """Отчёт версии: готовый из results или новый прогон."""
    path = args.out / version / "report.json"
    if path.is_file() and not args.fresh:
        try:
            rep = json.loads(path.read_text(encoding="utf-8"))
            if isinstance(rep, dict) and rep.get("format") == report.FORMAT and not report.cut(rep):  # старый или оборванный отчёт не годится
                return rep
        except (ValueError, KeyError, TypeError):  # недописан: прогон прервали
            print(f"Отчёт {path} не читается, проверяю версию {version} заново.")
    binary, source = release.get(version, args.cache)
    started = time.monotonic()
    rep = scan(binary, source, version, args.keep)
    if report.cut(rep) and time.monotonic() - started < LIMIT / 4:  # сбой бывает разовым; зависшую версию второй раз не ждём
        rep = scan(binary, source, version, args.keep)
    save(rep, None, args.out / version, not args.no_map)
    return rep


def save(rep: dict, diff: dict | None, folder: Path, page: bool = True) -> list[Path]:
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "report.json").write_text(json.dumps(rep, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
    (folder / "summary.txt").write_text(report.summary(rep, diff) + "\n", encoding="utf-8")
    if page:
        report.html(rep, diff, folder / "map.html")
    else:
        (folder / "map.html").unlink(missing_ok=True)  # карта прошлого прогона не подходит к новому отчёту
    return report.drafts(rep, diff, folder / "new_issues")


def stops(rep: dict, base: dict | None, diff: dict | None, accept: list[dict]) -> tuple[list[str], dict[str, str]]:
    """Из-за чего выпуск нельзя публиковать: (сервер упал, {id: что не так}). Итог остаётся в rep["verdict"].

    Проверки из report.QUIET не в счёт: они зависят от текста исходников и скорости машины, а не от ответов."""
    was = {c["id"]: c["status"] for c in base["checks"]} if base else {}
    by = {c["id"]: c for c in rep["checks"]}
    down = [i for i in report.SERVER if by.get(i, {}).get("status") == "fail"]  # и если прошлая версия упала так же: проверить сборку не вышло
    if by.get("cli.version", {}).get("status") == "fail" and by["cli.version"].get("crash"):
        down.append("cli.version")
    found = [(c["id"], f"проверка сломалась на ответе, {c['actual']}") for c in rep["checks"] if base  # не с чем сравнить: сломаться она могла и раньше
             if c["cause"] == "scanner-crash" and c["status"] == "fail" and c["area"] not in report.QUIET and c["id"] not in was]
    if diff and "server.start" not in down:  # не запустился: остальное только следствие
        found += [(i, "работало и перестало") for i in diff["regressed"] if by[i]["area"] not in report.QUIET and i not in down]
        lost = {c["id"] for c in diff["vanished"]} if down else set()  # после падения не выполнилось почти всё, причина уже названа
        found += [(i, what) for i, what in report.gone(diff) if i not in lost]
    why: dict[str, str] = {}
    for i, text in found:
        why[i] = f"{why[i]}; {text}" if i in why else text
    old = diff["old"].removesuffix("-local") if diff else None
    fine = {e["id"]: e["reason"] for e in accept if e["baseline"] == old and e["id"] in why}
    why = {i: text for i, text in why.items() if i not in fine}
    rep["verdict"] = {"down": down, "stops": why, "accepted": fine}
    return down, why


def previous(args: argparse.Namespace, number: str) -> dict:
    """Отчёт версии, с которой сравниваем."""
    if args.baseline and args.baseline.endswith(".json"):
        try:
            rep = json.loads(Path(args.baseline).read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, ValueError) as exc:
            raise SystemExit(f"Неверный файл отчёта {args.baseline}: {exc}") from exc
        if not (isinstance(rep, dict) and isinstance(rep.get("version"), str) and isinstance(rep.get("checks"), list) and rep["checks"] and isinstance(rep.get("schema"), dict) and isinstance(rep.get("answers"), dict)):
            raise SystemExit(f"Неверный файл отчёта {args.baseline}: нужны version, непустой список checks, schema и answers")
        if rep.get("format") != report.FORMAT:
            raise SystemExit(f"Отчёт {args.baseline} старого формата ({rep.get('format')}, нужен {report.FORMAT}): постройте его заново текущей версией сканера")
        return rep
    prev = (args.baseline or "").lstrip("v") or release.published(number or None, same=bool(args.binary) and not args.publish)
    return by_version(prev, args)


def cancelled(*_: object) -> None:
    Server.cancel()
    sys.exit(143)


def main() -> int:
    signal.signal(signal.SIGTERM, cancelled)
    for s in (sys.stdout, sys.stderr):
        s.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--release", metavar="X.Y.Z", help="версия выпуска; по умолчанию последняя")
    ap.add_argument("--binary", type=Path, help="своя сборка bsl-analyzer-app вместо выпуска")
    ap.add_argument("--publish", action="store_true", help="сборка для выпуска: сравнить с предыдущим, даже если выпуск с этим номером уже вышел")
    ap.add_argument("--source", type=Path, help="исходники этой сборки: корень репозитория с файлом Cargo.toml")
    ap.add_argument("--baseline", metavar="X.Y.Z|report.json|no", help="с чем сравнить; по умолчанию предыдущий выпуск с готовыми программами, no - не сравнивать")
    ap.add_argument("--out", type=Path, default=HERE / "results", help="папка отчётов")
    ap.add_argument("--cache", type=Path, default=HERE / "cache", help="папка скачанных выпусков")
    ap.add_argument("--no-map", action="store_true", help="не делать карту: останутся отчёт, сводка и код возврата")
    ap.add_argument("--fresh", action="store_true", help="прогнать прошлую версию заново, даже если её отчёт уже есть")
    ap.add_argument("--keep", action="store_true", help="не удалять временную папку")
    args = ap.parse_args()
    args.out, args.cache = args.out.resolve(), args.cache.resolve()
    accept = accepted()
    if args.baseline and args.baseline.endswith(".json") and not Path(args.baseline).is_file():
        ap.error(f"нет файла {args.baseline}")

    ver_down, ver_line = False, ""
    if args.binary:
        if not args.binary.is_file():
            ap.error(f"нет файла {args.binary}")
        if args.source and not (args.source / "Cargo.toml").is_file():
            ap.error(f"в {args.source} нет файла Cargo.toml")
        binary, source = args.binary.resolve(), args.source.resolve() if args.source else None
        ver_line, ver_down = release.binary_version_info(binary)
        found = re.search(r"\d+\.\d+\.\d+", ver_line)
        number = found.group() if found else ""
        version = (number or "0.0.0") + "-local"
    else:
        number = version = args.release.lstrip("v") if args.release else release.published()
        binary, source = release.get(version, args.cache)

    rep = scan(binary, source, version, args.keep)  # раньше прошлой версии: упавшую сборку видно и без сравнения
    if ver_down:
        entry = next((c for c in rep["checks"] if c["id"] == "cli.version"), None)
        if entry is None:
            rep["checks"].append({"id": "cli.version", "title": "Программа называет свою версию", "status": "fail", "tool": "cli version", "param": None, "area": "tool", "sev": "major", "cause": "cli", "crash": True, "expected": "bsl-analyzer X.Y.Z и код 0", "actual": ver_line})
        elif entry["status"] != "fail" or not entry.get("crash"):
            entry.update(status="fail", crash=True, actual=ver_line, note="Случилось при предварительном --version.")
    base, gaps = None, []
    if args.baseline != "no":
        try:
            base = previous(args, number)
        except (release.Unavailable, urllib.error.HTTPError) as exc:
            failed = sum(c["status"] == "fail" for c in rep["checks"])
            gaps.append(f"Сравнить не с чем, новые сбои не отличить от прежних. Всего не прошло проверок: {failed}. {exc}")
    diff = report.compare(rep, base) if base else None
    down, broken = stops(rep, base, diff, accept)
    if down or broken or report.cut(rep):
        print(f"Не прошло то, что проходило раньше: {len(down) + len(broken)}." if down or broken else f"Сравнение неполное: {'; '.join(report.cut(rep))}.", "Проверяю ещё раз, чтобы отсеять случайность.", flush=True)
        again = scan(binary, source, version, args.keep)
        down_again = stops(again, base, None, accept)[0]
        if down and not down_again:
            rep, again = again, rep  # показываем прогон, который дошёл до конца
        if down or down_again:
            report.crashed(rep, again)  # по оборванному прогону остальное не перепроверить
        else:
            report.confirm(rep, again, base)
        diff = report.compare(rep, base) if base else None
        down, broken = stops(rep, base, diff, accept)
    gaps += [("Не прошла самопроверка сканера: " if report.blind(c) else "") + f"{c['title']}. {c['actual']}" for c in rep["checks"] if (report.blind(c) or c["cause"] == "scanner-crash") and c["status"] == "fail"]
    if base and report.cut(base):
        gaps.append(f"Отчёт прошлой версии {base['version']} неполный, сравнению с ним верить нельзя. Не прошло: {'; '.join(report.cut(base))}")
    if base and not down and not broken and (same := report.blocked(rep)):  # новый сбой остановил бы выпуск сам
        gaps.append(f"Не прошло и в прошлой версии, поэтому часть проверок ничего не значит: {'; '.join(same)}")
    rep["gaps"] = gaps
    new = save(rep, diff, args.out / version, not args.no_map)
    print()
    print(report.summary(rep, diff))
    print("" if args.no_map else f"\nКарта: {args.out / version / 'map.html'}")
    if new:
        print(f"Черновики issue по новым причинам ({len(new)}): {args.out / version / 'new_issues'}")
    return 2 if down else 1 if broken else 3 if gaps else 0


if __name__ == "__main__":
    try:
        code = main()
    except SystemExit as exc:
        if isinstance(exc.code, str):
            print(exc.code, file=sys.stderr)
        elif exc.code != 2:  # с кодом 2 argparse выходит при ошибке в ключах, а здесь 2 - упавший сервер
            raise
        code = 4
    except release.Unavailable as exc:  # не скачалась сама проверяемая версия
        print(exc, file=sys.stderr)
        code = 4
    except Exception:  # noqa: BLE001 - код 1 значит «отвалилось», сбой сканера с ним путать нельзя
        traceback.print_exc()
        code = 4
    sys.exit(code)
