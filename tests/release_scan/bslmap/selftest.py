"""Проверка самих проверок: на испорченных данных они обязаны сработать."""

from __future__ import annotations

from pathlib import Path

from . import checks, model as m, stands
from .effects import EFFECTS
from .lab import Lab
from .server import ready

DAMAGE = {
    "Documents/ЗаказПокупателя.xml": ("<Name>Срочный</Name>", "<Name>Срочно</Name>"), "Documents/ЗаказПокупателя/Forms/ФормаДокумента/Ext/Form.xml": ("КонтрагентПриИзменении", "ДругойОбработчик"),
    "CommonModules/Запуск/Ext/Module.bsl": ("цены.ПЕРЕСЧИТАТЬ();", "А = 1;"), "Roles/Менеджер/Ext/Rights.xml": ("ГДЕ Срочный", "ГДЕ Другое"), "Configuration.xml": ("<ModalityUseMode>DontUse", "<ModalityUseMode>Use"),
    "Reports/АнализПродаж/Templates/ОсновнаяСхема/Ext/Template.xml": ("ВЫБРАТЬ Т.Ссылка", "ВЫБРАТЬ Т.Код"), "CommonModules/Цены/Ext/Module.bsl": ("Функция Курс(Знач Валюта)", "Функция Курс(Валюта, Дата)"),
}
MUST_FAIL = ["card.Document.ЗаказПокупателя", "form.bindings", "calls.ДругимРегистром.граф", "calls.ДругимРегистром.ссылки", "card.role", "template.schema", "module.CommonModules/Цены/Ext/Module.bsl.карта", "info.modes"]


def run(lab: Lab, binary: Path, ws: Path) -> None:
    blind = []
    for e in EFFECTS:
        if not lab.has(e.tool, e.param) or e.test is None or e.param in lab.required(e.tool):
            continue
        b = lab.call(e.stand, e.tool, e.rest)
        try:
            if e.test(b, b):
                blind.append(f"{e.tool}.{e.param}")
        except Exception:  # noqa: BLE001 - на ответе без параметра проверка и не должна проходить
            pass
    lab.add("scanner.effects", "Проверки параметров не проходят без самого параметра", not blind, area="source", sev="minor", cause="scanner", expected="каждая отличает ответ с параметром от ответа без него", actual=", ".join(blind))
    files = m.dump_files()
    for rel, (a, b) in DAMAGE.items():
        assert a in files[rel], rel
        files[rel] = files[rel].replace(a, b)
    bad = lab.child()
    try:
        root = stands.project(ws / "bad", files)
        ready(bad.start("dump", binary, stands.workspace(root, ws / "cache_bad"), ws / "bad_home"))
        bad.learn("dump")
        for step in (checks.objects, checks.forms, checks.calls, checks.maps, checks.kinds):
            step(bad)
        failed = {c["id"] for c in bad.checks if c["status"] == "fail"}
        good = {c["id"] for c in lab.checks if c["status"] == "pass"}
        missed = [i for i in MUST_FAIL if i in good and i not in failed]
        lab.add("scanner.damage", "Проверки замечают испорченную выгрузку", not missed, area="source", sev="minor", cause="scanner", expected="сбои: " + ", ".join(MUST_FAIL), actual="не заметили: " + ", ".join(missed))
    finally:
        bad.close()
