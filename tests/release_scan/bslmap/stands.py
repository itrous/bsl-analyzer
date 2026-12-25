"""Стенды: где и с какими ключами запущен сервер."""

from __future__ import annotations

import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from . import model as m
from .fake1c import PASSWORD, Fake1C
from .lab import Lab
from .server import ready, write

TITLES = {
    "dump": "проект с выгрузкой: mcp serve --profile workspace --mode stdio --enable-tool references", "ext": "та же выгрузка и расширение в src/cfe",
    "live": "выгрузка и подключения к базе из BSL_ONEC_CONNECTIONS_FILE", "faults": "подключения к базам, которые отвечают сбоем", "ref": "справка: mcp serve --profile reference",
    "odd": "модули в необычных кодировках", "rules": "проект, где включены все правила", "bad": "нарочно испорченная выгрузка",
}
SRC = "src/cf"
TOML = '[source]\nroot = "src/cf"\n'
RULES_PROJECT = {"catalog": "Товары"}


def project(root: Path, files: dict[str, str | bytes] | None = None, toml: str = TOML, more: dict[str, str | bytes] | None = None) -> Path:
    write(root, {f"{SRC}/{k}": v for k, v in (files if files is not None else m.dump_files()).items()} | {"bsl-analyzer.toml": toml} | (more or {}))
    return root


def workspace(root: Path, cache: Path, *more: str) -> list[str]:
    return ["mcp", "serve", "--profile", "workspace", "--mode", "stdio", "--source-dir", str(root), "--cache-dir", str(cache), "--enable-tool", "references", *more]


def odd_files() -> dict[str, str | bytes]:
    """Модули, записанные так, как их иногда сохраняют на самом деле."""
    f: dict[str, str | bytes] = dict(m.dump_files())
    text = "Функция {n}(Знач А) Экспорт\n\tВозврат А;\nКонецФункции\n"
    mods = {"СBOM": ("\ufeff" + text).format(n="МетодСBOM").encode("utf-8"), "СCRLF": text.format(n="МетодСCRLF").replace("\n", "\r\n").encode("utf-8"), "Пустой": b"", "БезПеревода": text.format(n="МетодБезПеревода").rstrip("\n").encode("utf-8"),
            "Кодировка1251": text.format(n="МетодВ1251").encode("cp1251"), "ДлиннаяСтрока": ("Функция МетодСДлиннойСтрокой() Экспорт\n\tВозврат \"" + "A" * 30000 + "\";\nКонецФункции\n").encode("utf-8")}
    for name, data in mods.items():
        o = m.common_module(name, "x")
        f |= {k: v for k, v in m.object_files(o).items() if k.endswith(".xml")}
        f[f"CommonModules/{name}/Ext/Module.bsl"] = data
    conf = str(f["Configuration.xml"])
    f["Configuration.xml"] = conf.replace("<CommonModule>Цены</CommonModule>", "<CommonModule>Цены</CommonModule>" + "".join(f"<CommonModule>{n}</CommonModule>" for n in mods))
    return f


def build(lab: Lab, binary: Path, ws: Path, fake: Fake1C) -> None:
    """Запускает все стенды и ждёт готовности."""
    main = project(ws / "main")
    ext = project(ws / "ext", toml=TOML + 'extensions = ["src/cfe/Доработки"]\n', more=m.extension_files("src/cfe/Доработки/"))
    odd = project(ws / "odd", odd_files())
    reg = ws / "connections.json"
    reg.write_text(json.dumps(fake.connections(), ensure_ascii=False), encoding="utf-8")
    env = {"BSL_ONEC_CONNECTIONS_FILE": str(reg), "MAP_USER": "Администратор", "MAP_PASSWORD": PASSWORD}
    plan = [("dump", workspace(main, ws / "cache_dump"), {}), ("ext", workspace(ext, ws / "cache_ext"), {}), ("odd", workspace(odd, ws / "cache_odd"), {}),
            ("live", workspace(main, ws / "cache_live"), env), ("faults", workspace(main, ws / "cache_faults"), env), ("ref", ["mcp", "serve", "--profile", "reference"], {})]
    took: dict[str, float | None] = {}

    def one(row: tuple) -> None:
        name, args, e = row
        took[name] = ready(lab.start(name, binary, args, ws, e), 180, reference=name == "ref")
    one(plan[0])
    lab.learn("dump")
    if not lab.schema:
        return  # не запустился первый, не запустятся и остальные
    with ThreadPoolExecutor(3) as pool:
        list(pool.map(one, plan[1:]))
    lab.learn("ref")
    late = [n for n, t in took.items() if t is None]
    lab.add("server.ready", "Индексы стендов построены", not late, area="index", sev="crit", cause="index-start", expected="поиск, граф и диагностики готовы не позже 180 с", actual="не готовы: " + ", ".join(late))
