"""Contract checks of the EDT facts extractor on authored archives."""

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
import zipfile

SCRIPT = Path(__file__).with_name("extract-edt-platform-facts.py")
SPEC = importlib.util.spec_from_file_location("extract_edt_platform_facts", SCRIPT)
extractor = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(extractor)

ENVIRONMENTS = 'environments="[SERVER]"'


def member(tag, en, ru):
    return f'<{tag} name="{en}" nameRu="{ru}" {ENVIRONMENTS}/>'


def constructor(*names, mandatory=0):
    params = "".join(f'<params name="{name}" nameRu="{name}"/>' for name in names)
    return f'<ctors code="0" minParams="{mandatory}">{params}</ctors>'


def platform_type(en, ru, members="", constructors=""):
    return en, (
        f'<Type name="{en}" nameRu="{ru}" {ENVIRONMENTS}>'
        f"<contextDef>{members}</contextDef>{constructors}</Type>"
    )


class DatesOfRenamedElements(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def facts(self, *versions, global_context=None):
        jars = []
        for version, types in versions:
            path = self.root / f"com._1c.g5.v8.dt.platform_v{version}_1.jar"
            with zipfile.ZipFile(path, "w") as archive:
                for stem, xml in types:
                    archive.writestr(f"resources/v{version}/types/{stem}.type", xml)
                if global_context:
                    archive.writestr(
                        f"resources/v{version}/GlobalContext.type",
                        f"<Context>{global_context[version]}</Context>",
                    )
            jars.append((extractor.parse_version(path), path))
        return extractor.merge_versions(jars, {})

    def date(self, facts, section, **wanted):
        found = [
            record["min_version"]
            for record in facts[section]
            if all(record[key] == value for key, value in wanted.items())
        ]
        self.assertEqual(len(found), 1, f"{section} {wanted}: {found}")
        return found[0]

    def test_a_member_renamed_in_english_keeps_its_first_version(self):
        facts = self.facts(
            ("8.3.8", [platform_type("File", "Файл", member("methods", "Exist", "Существует"))]),
            (
                "8.3.27",
                [
                    platform_type(
                        "File",
                        "Файл",
                        member("methods", "Exists", "Существует")
                        + member("methods", "ExistsAsync", "СуществуетАсинх"),
                    )
                ],
            ),
        )
        self.assertEqual(self.date(facts, "methods", name="Существует"), "8.3.8")
        self.assertEqual(self.date(facts, "methods", name="СуществуетАсинх"), "8.3.27")

    def test_the_former_name_of_the_callback_type_dates_it_and_is_not_written(self):
        def callback(en, ru="ОписаниеОповещения", *added):
            return platform_type(
                en,
                ru,
                member("properties", "Module", "Модуль"),
                constructor("ИмяПроцедуры", "Модуль", *added),
            )

        # Since the rename the former type has no Russian name in the archives.
        renamed = [
            callback("NotifyDescription", ""),
            callback("CallbackDescription", "ОписаниеОповещения", "ДополнительныеПараметры"),
        ]
        facts = self.facts(
            ("8.3.8", [callback("NotifyDescription")]),
            ("8.3.22", renamed),
            ("8.3.27", renamed),
        )
        self.assertEqual([t["english_name"] for t in facts["types"]], ["CallbackDescription"])
        for section in ("types", "properties", "constructors"):
            self.assertEqual([r["min_version"] for r in facts[section]], ["8.3.8"], section)

    def test_the_former_name_of_a_property_dates_it_and_is_not_written(self):
        former = member("properties", "CheckFileExist", "ПроверятьСуществованиеФайла")
        current = member("properties", "CheckFileExistence", "ПроверятьСуществованиеФайла")

        def dialog(members):
            return [platform_type("FileDialog", "ДиалогВыбораФайла", members)]

        facts = self.facts(
            ("8.3.8", dialog(former)),
            ("8.3.18", dialog(current)),
            ("8.3.19", dialog(former)),
            ("8.3.24", dialog(former + current)),
            ("8.3.27", dialog(former + current)),
        )
        self.assertEqual(
            [(p["english_name"], p["min_version"]) for p in facts["properties"]],
            [("CheckFileExistence", "8.3.8")],
        )

    def test_a_type_renamed_in_russian_too_is_a_new_type(self):
        title = member("properties", "Title", "Заголовок")
        facts = self.facts(
            ("8.3.8", [platform_type("ManagedForm", "УправляемаяФорма", title)]),
            ("8.3.27", [platform_type("ClientForm", "ФормаКлиента", title)]),
        )
        self.assertEqual(self.date(facts, "types", english_name="ClientForm"), "8.3.27")
        self.assertEqual(self.date(facts, "properties", type_name="ClientForm"), "8.3.27")

    def test_two_types_of_one_russian_name_do_not_share_dates(self):
        find = member("methods", "Find", "Найти")
        facts = self.facts(
            (
                "8.3.8",
                [
                    platform_type("Controls", "ЭлементыФормы", find),
                    platform_type("FormItems", "ЭлементыФормы"),
                ],
            ),
            (
                "8.3.27",
                [
                    platform_type("Controls", "ЭлементыФормы", find),
                    platform_type("FormItems", "ЭлементыФормы", find),
                ],
            ),
        )
        self.assertEqual(self.date(facts, "methods", type_name="Controls"), "8.3.8")
        self.assertEqual(self.date(facts, "methods", type_name="FormItems"), "8.3.27")

    def test_a_constructor_that_gained_parameters_keeps_its_first_version(self):
        facts = self.facts(
            ("8.3.8", [platform_type("Secure", "Защита", constructors=constructor("Клиент"))]),
            (
                "8.3.27",
                [platform_type("Secure", "Защита", constructors=constructor("Клиент", "Проверка"))],
            ),
        )
        self.assertEqual(self.date(facts, "constructors", type_name="Secure"), "8.3.8")

    def test_a_constructor_that_replaces_an_empty_one_is_the_same_only_if_it_may_stay_empty(self):
        for mandatory, expected in ((0, "8.3.8"), (1, "8.3.11")):
            message = constructor("Запись", "КопироватьВложения", mandatory=mandatory)
            facts = self.facts(
                ("8.3.8", [platform_type("SMSMessage", "SMSСообщение", constructors=constructor())]),
                ("8.3.11", [platform_type("SMSMessage", "SMSСообщение", constructors=message)]),
                ("8.3.27", [platform_type("SMSMessage", "SMSСообщение", constructors=message)]),
            )
            dates = [c["min_version"] for c in facts["constructors"] if c["parameters"]]
            self.assertEqual(dates, [expected], f"mandatory: {mandatory}")

    def test_a_constructor_added_beside_another_is_new(self):
        old = constructor("Имя")
        facts = self.facts(
            ("8.3.8", [platform_type("Key", "Ключ", constructors=old)]),
            (
                "8.3.27",
                [platform_type("Key", "Ключ", constructors=old + constructor("Имя", "Вид"))],
            ),
        )
        dates = {len(c["parameters"]): c["min_version"] for c in facts["constructors"]}
        self.assertEqual(dates, {1: "8.3.8", 2: "8.3.27"})

    def test_a_global_property_renamed_in_english_keeps_its_first_version(self):
        facts = self.facts(
            ("8.3.8", []),
            ("8.3.27", []),
            global_context={
                "8.3.8": member("properties", "Old", "Свойство"),
                "8.3.27": member("properties", "New", "Свойство"),
            },
        )
        self.assertEqual(self.date(facts, "properties", english_name="New"), "8.3.8")

    def test_the_gate_refuses_an_element_that_became_newer(self):
        facts = self.facts(
            ("8.3.8", [platform_type("File", "Файл")]),
            (
                "8.3.27",
                [platform_type("File", "Файл", member("methods", "Exists", "Существует"))],
            ),
        )
        overlays = self.root / "overlays.json"
        overlays.write_text("{}", encoding="utf-8")

        def verify(date_of_method, date_of_type="8.3.8"):
            previous = json.loads(json.dumps(facts))
            previous["types"][0]["min_version"] = date_of_type
            previous["methods"][0]["min_version"] = date_of_method
            path = self.root / "previous.json"
            path.write_text(json.dumps(previous, ensure_ascii=False), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                extractor.verify_equivalence(facts, path, overlays)

        verify("8.3.27")
        with self.assertRaises(SystemExit):
            verify("8.3.8")
        with self.assertRaises(SystemExit) as failure:
            verify("8.3.18")
        self.assertIn("methods: Файл.Существует moved from 8.3.18 to 8.3.27", str(failure.exception))
        with self.assertRaises(SystemExit) as failure:
            verify("8.3.27", date_of_type="8.0")
        self.assertIn("types: Файл moved from 8.0 to 8.3.8", str(failure.exception))

    def refusal(self, facts, previous, corrections=None):
        overlays = self.root / "overlays.json"
        overlays.write_text(json.dumps(corrections or {}), encoding="utf-8")
        path = self.root / "previous.json"
        path.write_text(json.dumps(previous, ensure_ascii=False), encoding="utf-8")
        try:
            with contextlib.redirect_stdout(io.StringIO()):
                extractor.verify_equivalence(facts, path, overlays)
        except SystemExit as failure:
            return str(failure)
        return None

    def test_the_gate_notices_that_the_oldest_archive_is_missing(self):
        file = [platform_type("File", "Файл")]
        full = self.facts(("8.3.8", file), ("8.3.27", file))
        without_the_oldest = self.facts(("8.3.11", file), ("8.3.27", file))
        self.assertIsNone(self.refusal(full, full))
        self.assertIn("types: Файл moved from 8.3.8 to 8.3.11", self.refusal(without_the_oldest, full))

    def test_the_gate_compares_constructors(self):
        facts = self.facts(
            ("8.3.8", [platform_type("Key", "Ключ", constructors=constructor("Имя"))]),
            ("8.3.27", [platform_type("Key", "Ключ", constructors=constructor("Имя"))]),
        )
        newer = json.loads(json.dumps(facts))
        newer["constructors"][0]["min_version"] = "8.3.27"
        self.assertIsNone(self.refusal(facts, facts))
        self.assertIn("constructors: Ключ(Имя) moved from 8.3.8 to 8.3.27", self.refusal(newer, facts))

    def test_the_gate_tells_two_members_of_one_russian_name_apart(self):
        both = member("methods", "Get", "Получить") + member("methods", "Fetch", "Получить")
        facts = self.facts(("8.3.8", [platform_type("Key", "Ключ", both)]), ("8.3.27", [platform_type("Key", "Ключ", both)]))
        newer = json.loads(json.dumps(facts))
        newer["methods"][1]["min_version"] = "8.3.27"
        self.assertIn("methods: Ключ.Получить moved from 8.3.8 to 8.3.27", self.refusal(newer, facts))
        # Renamed in English and as old as it was: nothing to refuse.
        renamed = json.loads(json.dumps(facts))
        renamed["methods"][1]["english_name"] = "Obtain"
        self.assertIsNone(self.refusal(renamed, facts))
        # Renamed and newer: the namesake that stayed does not vouch for it.
        renamed["methods"][1]["min_version"] = "8.3.27"
        self.assertIn("methods: Ключ.Получить moved from 8.3.8 to 8.3.27", self.refusal(renamed, facts))
        # Gone, while the namesake is as new as it was: nothing became newer.
        without_the_old = json.loads(json.dumps(newer))
        del without_the_old["methods"][0]
        self.assertIsNone(self.refusal(without_the_old, newer))

    def test_the_gate_compares_a_constructor_extended_with_optional_parameters(self):
        def key_type(*params, mandatory=1):
            ctors = constructor(*params, mandatory=mandatory) if params else ""
            return [platform_type("Key", "Ключ", constructors=ctors)]

        previous = self.facts(("8.3.8", key_type()), ("8.3.17", key_type("Имя")), ("8.3.27", key_type("Имя")))
        extended_later = self.facts(("8.3.8", key_type()), ("8.3.27", key_type("Имя", "Вид", mandatory=1)))
        self.assertIn(
            "constructors: Ключ(Имя) moved from 8.3.17 to 8.3.27",
            self.refusal(extended_later, previous),
        )
        mandatory_addition = self.facts(("8.3.8", key_type()), ("8.3.27", key_type("Имя", "Вид", mandatory=2)))
        self.assertIsNone(self.refusal(mandatory_addition, previous))

        # Replacing a parameterless constructor with an all-optional one is also an extension.
        empty_prev = self.facts(("8.3.27", [platform_type("SMSMessage", "SMSСообщение", constructors=constructor())]))
        empty_prev["constructors"][0]["min_version"] = "8.3.27"
        optional_now = json.loads(json.dumps(empty_prev))
        optional_now["constructors"] = [
            {
                **empty_prev["constructors"][0],
                "min_version": "8.5.1",
                "parameters": [
                    {"name": "Запись", "param_type": None, "is_optional": True},
                    {"name": "КопироватьВложения", "param_type": None, "is_optional": True},
                ],
            }
        ]
        self.assertIn(
            "constructors: SMSСообщение() moved from 8.3.27 to 8.5.1",
            self.refusal(optional_now, empty_prev),
        )

    def test_the_gate_keeps_existing_overload_separate_when_owner_is_renamed(self):
        def key(en, ctors):
            return [platform_type(en, "Ключ", constructors=ctors)]

        short = constructor("Имя", mandatory=1)
        kept = constructor("Имя", "Вид", mandatory=1)
        extended = constructor("Имя", "Путь", mandatory=1)
        history = [("8.3.8", key("OldKey", short)), ("8.3.17", key("OldKey", short + kept))]
        previous = self.facts(*history, ("8.3.27", key("OldKey", short + kept)))
        renamed = self.facts(*history, ("8.3.27", key("NewKey", extended + kept)))
        self.assertEqual(
            {c["parameters"][-1]["name"]: c["min_version"] for c in renamed["constructors"]},
            {"Вид": "8.3.17", "Путь": "8.3.8"},
        )
        self.assertIsNone(self.refusal(renamed, previous))

        # Refining a kept overload's tail parameter type still pairs it with its own predecessor
        # and does not let it masquerade as an extension of the shorter overload.
        next(c for c in renamed["constructors"] if c["parameters"][-1]["name"] == "Вид")[
            "parameters"
        ][-1]["param_type"] = "Число"
        extractor.carry_older_dates(renamed, previous, "8.3.8")
        self.assertEqual(
            {c["parameters"][-1]["name"]: c["min_version"] for c in renamed["constructors"]},
            {"Вид": "8.3.17", "Путь": "8.3.8"},
        )
        self.assertIsNone(self.refusal(renamed, previous))

    def test_a_former_type_does_not_overwrite_constructor_optionality(self):
        ru = "ОписаниеОповещения"
        ctors = constructor("Имя", "Модуль", mandatory=2)
        facts = self.facts(
            ("8.3.8", [platform_type("NotifyDescription", ru, constructors=constructor("Имя"))]),
            (
                "8.3.27",
                [
                    platform_type("CallbackDescription", ru, constructors=ctors),
                    platform_type("NotifyDescription", "", constructors=ctors),
                ],
            ),
        )
        self.assertEqual(self.date(facts, "constructors", type_name="CallbackDescription"), "8.3.8")

    def test_of_two_constructors_of_one_signature_the_less_demanding_stays(self):
        lenient, strict = constructor("Режим"), constructor("Режим", mandatory=1)
        for ctors in (lenient + strict, strict + lenient):
            facts = self.facts(("8.3.27", [platform_type("Manager", "Менеджер", constructors=ctors)]))
            optional = [[p["is_optional"] for p in c["parameters"]] for c in facts["constructors"]]
            self.assertEqual(optional, [[True]])

        typed = lambda t, n: (
            f'<ctors code="{n}" minParams="{n}">'
            f'<params name="Value" nameRu="Значение" type="/resources/v8.3.27/types/{t}.type#/"/>'
            f"</ctors>"
        )
        for ctors in (
            typed("String", 0) + typed("Number", 1),
            typed("Number", 1) + typed("String", 0),
        ):
            facts = self.facts(
                (
                    "8.3.27",
                    [
                        platform_type("String", "Строка"),
                        platform_type("Number", "Число"),
                        platform_type("Manager", "Менеджер", constructors=ctors),
                    ],
                )
            )
            self.assertEqual(
                sorted(
                    (c["parameters"][0]["param_type"], c["parameters"][0]["is_optional"])
                    for c in facts["constructors"]
                ),
                [("Строка", True), ("Число", False)],
            )
            dated = self.facts(
                ("8.3.8", [platform_type("Manager", "Менеджер", constructors=constructor())]),
                (
                    "8.3.27",
                    [
                        platform_type("String", "Строка"),
                        platform_type("Number", "Число"),
                        platform_type("Manager", "Менеджер", constructors=ctors),
                    ],
                ),
            )
            self.assertEqual(
                {c["parameters"][0]["param_type"]: c["min_version"] for c in dated["constructors"]},
                {"Строка": "8.3.8", "Число": "8.3.27"},
            )

    def test_the_gate_notices_a_parameter_that_became_mandatory(self):
        def manager(mandatory):
            ctors = constructor("Режим", mandatory=mandatory)
            return self.facts(("8.3.27", [platform_type("Manager", "Менеджер", constructors=ctors)]))

        self.assertIsNone(self.refusal(manager(0), manager(1)))
        self.assertIn(
            "constructors: Manager(Режим) takes at least 1 arguments instead of 0",
            self.refusal(manager(1), manager(0)),
        )

    def test_the_result_of_an_asynchronous_call_is_a_promise(self):
        def call(en, ru, result):
            return (
                f'<methods name="{en}" nameRu="{ru}" {ENVIRONMENTS} '
                f'retValType="/resources/v8.3.27/types/{result}.type#/"/>'
            )

        calls = call("Read", "Прочитать", "$String$Promise") + call("Close", "Закрыть", "Promise")
        facts = self.facts(
            (
                "8.3.27",
                [
                    platform_type("Reader", "Читатель", calls),
                    ("$String$Promise", '<Type name="$String$Promise"/>'),
                    ("Promise", '<Type name="Promise"/>'),
                ],
            )
        )
        self.assertEqual(
            {m["name"]: m["return_type"] for m in facts["methods"]},
            {"Прочитать": "Обещание", "Закрыть": "Обещание"},
        )

    def test_the_previous_facts_date_what_the_archives_cannot(self):
        members = member("methods", "Close", "Закрыть") + member("methods", "Hide", "Скрыть")
        facts = self.facts(
            ("8.3.8", [platform_type("OldForm", "СтараяФорма", members), platform_type("Boolean", "Булево")]),
            ("8.3.27", [platform_type("Form", "Форма", members), platform_type("Boolean", "Булево")]),
            global_context={"8.3.8": member("methods", "Find", "Найти"), "8.3.27": member("methods", "Find", "Найти")},
        )
        previous = json.loads(json.dumps(facts))
        dates = {"Форма": "8.2", "Закрыть": "8.2 (в режиме совместимости)", "Скрыть": "8.5.1", "Найти": "8.0"}
        for section in ("types", "methods", "global_functions"):
            for record in previous[section]:
                record["min_version"] = dates.get(record["name"])
        previous["global_functions"].append(
            {**previous["global_functions"][0], "name": "Булево", "english_name": "Boolean"}
        )
        previous["types"] = [t for t in previous["types"] if t["name"] != "Булево"]

        extractor.carry_older_dates(facts, previous, "8.3.8")
        self.assertEqual(self.date(facts, "types", name="Форма"), "8.2")
        self.assertEqual(self.date(facts, "methods", name="Закрыть"), "8.2")
        self.assertEqual(self.date(facts, "methods", name="Скрыть"), "8.3.27", "an archive has it already")
        self.assertEqual(self.date(facts, "global_functions", name="Найти"), "8.0")
        # The oldest archive has it and nothing tells since when; a function of the same
        # name is not the type.
        self.assertIsNone(self.date(facts, "types", name="Булево"))

    def test_the_previous_date_is_found_after_a_rename_in_english(self):
        both = member("methods", "Get", "Получить") + member("methods", "Fetch", "Получить")
        key = [platform_type("Key", "Ключ", both)]
        facts = self.facts(("8.3.8", key), ("8.3.27", key))
        previous = json.loads(json.dumps(facts))
        for record, version in zip(previous["methods"], ("8.0", "8.1")):
            record["min_version"] = version
        previous["types"][0].update(english_name="FormerKey", min_version="8.0")
        for record in previous["methods"]:
            record["type_name"] = "FormerKey"
        namesakes = json.loads(json.dumps(facts))
        extractor.carry_older_dates(facts, previous, "8.3.8")
        self.assertEqual(self.date(facts, "types", name="Ключ"), "8.0")
        self.assertEqual([m["min_version"] for m in facts["methods"]], ["8.0", "8.1"])

        previous["types"][0]["english_name"] = "Key"
        for record in previous["methods"]:
            record["type_name"] = "Key"
        extractor.carry_older_dates(namesakes, previous, "8.3.8")
        self.assertEqual([m["min_version"] for m in namesakes["methods"]], ["8.0", "8.1"])

        # When one of two same-Russian methods stays and the other is renamed in English,
        # the renamed member inherits only from the disappeared predecessor.
        key_with = lambda en: [
            platform_type("Key", "Ключ", member("methods", "Get", "Получить") + member("methods", en, "Получить"))
        ]
        prev_ren = self.facts(("8.3.8", key_with("Fetch")), ("8.3.27", key_with("Fetch")))
        for record in prev_ren["methods"]:
            record["min_version"] = {"Get": "8.0", "Fetch": "8.3.6"}[record["english_name"]]
        renamed_facts = self.facts(("8.3.8", key_with("Fetch")), ("8.3.27", key_with("Obtain")))
        extractor.carry_older_dates(renamed_facts, prev_ren, "8.3.8")
        self.assertEqual(self.date(renamed_facts, "methods", english_name="Get"), "8.0")
        self.assertEqual(self.date(renamed_facts, "methods", english_name="Obtain"), "8.3.6")
        self.assertIsNone(self.refusal(renamed_facts, prev_ren))

    def test_undated_exact_record_does_not_borrow_a_namesakes_date(self):
        both = member("methods", "Get", "Получить") + member("methods", "Fetch", "Получить")
        key = [platform_type("Key", "Ключ", both)]
        facts = self.facts(("8.3.8", key), ("8.3.27", key))
        previous = json.loads(json.dumps(facts))
        for record in previous["methods"]:
            record["min_version"] = None if record["english_name"] == "Get" else "8.5.1"
        extractor.carry_older_dates(facts, previous, "8.3.8")
        self.assertIsNone(self.date(facts, "methods", english_name="Get"))
        self.assertEqual(self.date(facts, "methods", english_name="Fetch"), "8.3.8")

    def test_constructor_overloads_of_same_parameter_names_keep_their_own_dates(self):
        archive = self.facts(
            ("8.5.1", [platform_type("Manager", "Менеджер", constructors=constructor("Режим", mandatory=1))])
        )
        archive["constructors"][0]["parameters"][0]["param_type"] = "Число"
        previous = json.loads(json.dumps(archive))
        previous["constructors"].append(
            dict(
                previous["constructors"][0],
                id=1,
                min_version="8.5.4",
                parameters=[dict(previous["constructors"][0]["parameters"][0], param_type="Строка")],
            )
        )
        rebuilt = json.loads(json.dumps(archive))
        extractor.carry_newer_records(rebuilt, previous, "8.5.1")
        extractor.carry_older_dates(rebuilt, previous, "8.5.1")
        self.assertEqual([c["min_version"] for c in rebuilt["constructors"]], ["8.5.1", "8.5.4"])
        self.assertEqual(extractor.carry_newer_records(json.loads(json.dumps(archive)), rebuilt, "8.5.1"), 1)
        self.assertIsNone(self.refusal(archive, rebuilt))

    def test_replaced_constructor_with_optional_tail_keeps_earlier_date(self):
        short = [platform_type("Key", "Ключ", constructors=constructor("Имя", mandatory=1))]
        previous = self.facts(("8.3.8", short), ("8.3.27", short))
        previous["constructors"][0]["min_version"] = "8.0"
        extended = [platform_type("Key", "Ключ", constructors=constructor("Имя", "Вид", mandatory=1))]
        facts = self.facts(("8.3.8", short), ("8.3.27", extended))
        extractor.carry_older_dates(facts, previous, "8.3.8")
        self.assertEqual(facts["constructors"][0]["min_version"], "8.0")
        self.assertIsNone(self.refusal(facts, previous))

        undated = json.loads(json.dumps(facts))
        undated["constructors"][0]["min_version"] = None
        self.assertIn("constructors: Ключ(Имя) lost its date 8.0", self.refusal(undated, previous))

        empty = [platform_type("Box", "Коробка", constructors=constructor())]
        prev_empty = self.facts(("8.3.8", empty), ("8.3.27", empty))
        prev_empty["constructors"][0]["min_version"] = "8.0"
        opt_empty = self.facts(
            ("8.3.8", empty),
            ("8.3.27", [platform_type("Box", "Коробка", constructors=constructor("Вид", mandatory=0))]),
        )
        extractor.carry_older_dates(opt_empty, prev_empty, "8.3.8")
        self.assertEqual(opt_empty["constructors"][0]["min_version"], "8.0")

        # Two overloads sharing parameter names keep their distinct dates when extended.
        typed_prev = self.facts(("8.3.27", [platform_type("Manager", "Менеджер")]))
        typed_prev["constructors"] = [
            dict(
                id=i,
                type_name="Manager",
                min_version=ver,
                parameters=[dict(name="Режим", param_type=param_type, is_optional=False)],
            )
            for i, (param_type, ver) in enumerate([("Число", "8.0"), ("Строка", "8.2")])
        ]
        typed_facts = json.loads(json.dumps(typed_prev))
        for ctor in typed_facts["constructors"]:
            ctor["parameters"].append(dict(name="Вид", is_optional=True))
        self.assertIsNone(self.refusal(typed_facts, typed_prev))
        for ctor in typed_facts["constructors"]:
            ctor["min_version"] = "8.3.27"
        extractor.carry_older_dates(typed_facts, typed_prev, "8.3.27")
        self.assertEqual([c["min_version"] for c in typed_facts["constructors"]], ["8.0", "8.2"])
        self.assertIsNone(self.refusal(typed_facts, typed_prev))

        # An undated exact predecessor must not borrow its typed sibling's date on extension.
        typed_prev["constructors"][0]["min_version"] = None
        for ctor in typed_facts["constructors"]:
            ctor["min_version"] = "8.3.27"
        extractor.carry_older_dates(typed_facts, typed_prev, "8.3.27")
        self.assertEqual([c["min_version"] for c in typed_facts["constructors"]], [None, "8.2"])

        # An extended overload already claimed by its typed predecessor is not reused against
        # a disappeared differently-typed sibling.
        typed_prev["constructors"][0]["min_version"] = "8.0"
        only_str = json.loads(json.dumps(typed_facts))
        only_str["constructors"] = [only_str["constructors"][1]]
        only_str["constructors"][0]["min_version"] = "8.3.27"
        extractor.carry_older_dates(only_str, typed_prev, "8.3.27")
        self.assertEqual(only_str["constructors"][0]["min_version"], "8.2")
        self.assertIsNone(self.refusal(only_str, typed_prev))

    def test_the_gate_refuses_a_lost_date(self):
        file = [platform_type("File", "Файл", member("methods", "Exist", "Существует"))]
        facts = self.facts(("8.3.8", file), ("8.3.27", file))
        undated = json.loads(json.dumps(facts))
        undated["types"][0]["min_version"] = None
        self.assertIsNone(self.refusal(undated, undated))
        self.assertIn("types: Файл lost its date 8.3.8", self.refusal(undated, facts))

        # Suffixed compatibility-mode dates in previous facts are still checked for drift and loss.
        suffixed_prev = json.loads(json.dumps(facts))
        suffixed_prev["types"][0]["min_version"] = "8.0 (в режиме совместимости с версией 8.0 и последующими)"
        self.assertIn("types: Файл moved from 8.0 to 8.3.8", self.refusal(facts, suffixed_prev))
        self.assertIn("types: Файл lost its date 8.0", self.refusal(undated, suffixed_prev))

        # Losing a date across an English rename (type or member) is refused too.
        renamed_type_prev = json.loads(json.dumps(facts))
        renamed_type_prev["types"][0].update(english_name="FormerFile", min_version="8.0")
        self.assertIn("types: Файл lost its date 8.0", self.refusal(undated, renamed_type_prev))

        undated_method = json.loads(json.dumps(facts))
        undated_method["methods"][0].update(english_name="Exists", min_version=None)
        prev_method = json.loads(json.dumps(facts))
        prev_method["methods"][0]["min_version"] = "8.0"
        self.assertIn("methods: Файл.Существует lost its date 8.0", self.refusal(undated_method, prev_method))

        # A surviving undated namesake is not a rename of a disappeared dated sibling.
        only_get = self.facts(("8.3.27", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))]))
        prev_pair = json.loads(json.dumps(only_get))
        prev_pair["methods"][0]["min_version"] = None
        prev_pair["methods"].append(dict(prev_pair["methods"][0], id=1, english_name="Fetch", min_version="8.0"))
        extractor.carry_older_dates(only_get, prev_pair, "8.3.27")
        self.assertIsNone(self.refusal(only_get, prev_pair))

        # A new dated namesake does not mask an exact record losing its date.
        prev_suffixed = self.facts(("8.3.27", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))]))
        prev_suffixed["methods"][0]["min_version"] = "8.0 (в режиме совместимости)"
        masked = json.loads(json.dumps(prev_suffixed))
        masked["methods"][0]["min_version"] = None
        masked["methods"].append(dict(masked["methods"][0], id=1, english_name="Fetch", min_version="8.0"))
        self.assertIn("methods: Ключ.Получить lost its date 8.0", self.refusal(masked, prev_suffixed) or "")

    def test_the_attested_surface_includes_the_members_overlays_add(self):
        facts = self.facts(("8.3.27", [platform_type("Form", "Форма", member("properties", "Title", "Заголовок"))]))
        attested = {"type": "Form", "members": {"properties": ["Title", "Mode"], "methods": ["Dock"]}}
        overlays = {"type_member_surface_attestations": [attested]}
        self.assertIn("miss_m=['Dock'], miss_p=['Mode']", self.refusal(facts, facts, overlays))
        overlays["removed_members"] = [
            {"kind": "method", "canonical_type": "Form", "english_name": "Dock"},
            {"kind": "global_function", "english_name": "Mode"},
        ]
        self.assertIn("miss_m=[], miss_p=['Mode']", self.refusal(facts, facts, overlays))
        overlays["type_property_additions"] = [{"canonical_type": "Form", "english_name": "Mode"}]
        self.assertIsNone(self.refusal(facts, facts, overlays))
        self.assertIsNone(
            self.refusal(
                facts,
                facts,
                {
                    "schema_version": 1,
                    "method_parameter_overrides": [],
                    "removed_members": None,
                    "type_property_additions": None,
                    "type_member_surface_attestations": None,
                },
            )
        )

    def test_records_newer_than_the_archives_are_carried_over(self):
        facts = self.facts(
            ("8.5.1", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))])
        )
        previous = json.loads(json.dumps(facts))
        get = previous["methods"][0]
        previous["methods"] += [
            {**get, "min_version": "8.5.4"},
            {**get, "name": "Удалить", "english_name": "Delete", "min_version": "8.5.4"},
            {
                **get,
                "name": "&lt;Имя",
                "english_name": "&lt;Queue name&gt;.Clear",
                "min_version": "8.5.4",
                "documentation": {"syntax": "Очистить()"},
            },
            {**get, "name": "Старый", "english_name": "Old", "min_version": "8.5.1"},
            {**get, "name": "Режим", "english_name": "Mode", "min_version": "8.3 (в режиме)"},
        ]
        self.assertEqual(extractor.carry_newer_records(facts, previous, "8.5.1"), 2)
        self.assertEqual(
            [(m["id"], m["name"], m["english_name"]) for m in facts["methods"]],
            [(0, "Получить", "Get"), (1, "Удалить", "Delete"), (2, "Очистить", "Clear")],
        )

    def test_carry_newer_records_deduplicates_within_carried_and_keeps_shared_ru_owners(self):
        controls = platform_type("Controls", "ЭлементыФормы")
        form_items = platform_type(
            "FormItems",
            "ЭлементыФормы",
            member("methods", "Find", "Найти") + member("properties", "Count", "Количество"),
        )
        now = self.facts(("8.5.1", [controls]))
        prev = self.facts(("8.5.1", [controls]), ("8.5.4", [controls, form_items]))
        prev["properties"].append(dict(prev["properties"][-1]))
        carried = extractor.carry_newer_records(now, prev, "8.5.1")
        self.assertEqual(carried, 3)
        self.assertEqual([t["english_name"] for t in now["types"]], ["Controls", "FormItems"])
        self.assertEqual([m["type_name"] for m in now["methods"]], ["FormItems"])
        self.assertEqual(len(now["properties"]), 1)

    def test_the_gate_handles_missing_parameters_and_case_or_owner_renames(self):
        old = self.facts(
            ("8.3.27", [platform_type("OldManager", "Менеджер", constructors=constructor("Режим"))])
        )
        new_strict = self.facts(
            (
                "8.3.27",
                [
                    platform_type(
                        "NewManager", "Менеджер", constructors=constructor("режим", mandatory=1)
                    )
                ],
            )
        )
        self.assertIn(
            "takes at least 1 arguments instead of 0",
            self.refusal(new_strict, old),
        )

        # HBK-shaped zero-argument constructors omit the `parameters` key entirely.
        no_params = self.facts(("8.5.1", [platform_type("Doc", "Документ")]))
        no_params["constructors"].append(
            {"id": 0, "type_name": "Doc", "variant_name": "Default", "min_version": "8.5.4"}
        )
        self.assertIsNone(self.refusal(no_params, no_params))

        # Gaining or changing a Russian owner name must keep matching the English owner.
        unnamed_old = self.facts(
            ("8.3.27", [platform_type("Manager", "", constructors=constructor("Режим"))])
        )
        named_strict = self.facts(
            (
                "8.3.27",
                [platform_type("Manager", "Менеджер", constructors=constructor("Режим", mandatory=1))],
            )
        )
        self.assertIn("takes at least 1 arguments instead of 0", self.refusal(named_strict, unnamed_old) or "")

    def test_carry_newer_records_keeps_same_ru_members_and_picks_lenient_constructor(self):
        base = platform_type("Key", "Ключ")
        both = member("methods", "Get", "Получить") + member("methods", "Fetch", "Получить")
        now = self.facts(("8.5.1", [base]))
        prev = self.facts(("8.5.1", [base]), ("8.5.4", [platform_type("Key", "Ключ", both)]))
        count = extractor.carry_newer_records(now, prev, "8.5.1")
        self.assertEqual(count, 2)
        self.assertEqual(sorted(m["english_name"] for m in now["methods"]), ["Fetch", "Get"])
        self.assertIsNone(self.refusal(now, prev))

        # A carried sibling sharing the Russian name of an existing archive method is not a rename.
        now_with_get = self.facts(
            ("8.5.1", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))])
        )
        prev_with_sibling = json.loads(json.dumps(now_with_get))
        prev_with_sibling["methods"].append(
            {**prev_with_sibling["methods"][0], "id": 1, "english_name": "Fetch", "min_version": "8.5.4"}
        )
        self.assertEqual(extractor.carry_newer_records(now_with_get, prev_with_sibling, "8.5.1"), 1)
        self.assertEqual(sorted(m["english_name"] for m in now_with_get["methods"]), ["Fetch", "Get"])
        self.assertIsNone(self.refusal(now_with_get, prev_with_sibling))

        # Template methods without a `documentation.syntax` entry must not crash carry-over.
        no_doc_now = self.facts(("8.5.1", [platform_type("Key", "Ключ")]))
        no_doc_prev = json.loads(json.dumps(no_doc_now))
        no_doc_prev["methods"] = [
            {
                "id": 0,
                "type_name": "Key",
                "name": "&lt;Имя",
                "english_name": "&lt;Key name&gt;.Clear",
                "min_version": "8.5.4",
            }
        ]
        self.assertEqual(extractor.carry_newer_records(no_doc_now, no_doc_prev, "8.5.1"), 1)
        self.assertEqual(no_doc_now["methods"][0]["english_name"], "Clear")

        # Correlated multi-parameter overloads stay separate (no cross-product of param types),
        # and an earlier duplicate of one overload dates only that overload.
        same_rel_now = self.facts(("8.5.1", [platform_type("Manager", "Менеджер")]))
        same_rel_prev = json.loads(json.dumps(same_rel_now))
        same_rel_prev["constructors"] = [
            {
                "id": 0,
                "type_name": "Manager",
                "variant_name": "strict",
                "min_version": "8.5.4",
                "parameters": [{"name": "Режим", "param_type": "Число", "is_optional": False}],
            },
            {
                "id": 1,
                "type_name": "Manager",
                "variant_name": "lenient",
                "min_version": "8.5.4",
                "parameters": [{"name": "Режим", "param_type": "Строка", "is_optional": True}],
            },
            {
                "id": 2,
                "type_name": "Manager",
                "variant_name": "strict_old",
                "min_version": "8.5.2",
                "parameters": [{"name": "Режим", "param_type": "Число", "is_optional": False}],
            },
        ]
        extractor.carry_newer_records(same_rel_now, same_rel_prev, "8.5.1")
        self.assertEqual(
            sorted(
                (c["min_version"], extractor.mandatory_count(c["parameters"]), c["parameters"][0]["param_type"])
                for c in same_rel_now["constructors"]
            ),
            [("8.5.2", 1, "Число"), ("8.5.4", 0, "Строка")],
        )

        # Two-parameter correlated overloads never merge into independent unions.
        pair_now = self.facts(("8.5.1", [platform_type("Manager", "Менеджер")]))
        pair_prev = json.loads(json.dumps(pair_now))
        pair_prev["constructors"] = [
            {
                "id": i,
                "type_name": "Manager",
                "variant_name": str(i),
                "min_version": "8.5.4",
                "parameters": [
                    {"name": n, "param_type": t, "is_optional": False}
                    for n, t in zip("AB", pair)
                ],
            }
            for i, pair in enumerate([("Строка", "Число"), ("Число", "Строка")])
        ]
        extractor.carry_newer_records(pair_now, pair_prev, "8.5.1")
        self.assertEqual(len(pair_now["constructors"]), 2)
        self.assertFalse(
            any(
                all("Число" in p["param_type"].split(", ") for p in c["parameters"])
                for c in pair_now["constructors"]
            )
        )

        # Archive boundary: a newer lenient overload is carried alongside an archive strict one,
        # whether or not `prev` also carries the older strict copy.
        for drop_old_copy in (False, True):
            arch_now = self.facts(
                (
                    "8.5.1",
                    [
                        platform_type(
                            "Manager", "Менеджер", constructors=constructor("Режим", mandatory=1)
                        )
                    ],
                )
            )
            arch_prev = json.loads(json.dumps(arch_now))
            c0 = arch_prev["constructors"][0]
            arch_prev["constructors"].append(
                {
                    **c0,
                    "id": 1,
                    "variant_name": "later",
                    "min_version": "8.5.4",
                    "parameters": [{**c0["parameters"][0], "is_optional": True}],
                }
            )
            if drop_old_copy:
                del arch_prev["constructors"][0]
            self.assertEqual(extractor.carry_newer_records(arch_now, arch_prev, "8.5.1"), 1)
            self.assertIsNone(self.refusal(arch_now, arch_prev))

        # Distinct-release overloads keep their true min_version instead of backdating the lenient one.
        ctor_now = self.facts(("8.5.1", [platform_type("Manager", "Менеджер")]))
        ctor_prev = json.loads(json.dumps(ctor_now))
        ctor_prev["constructors"] = [
            {
                "id": 0,
                "type_name": "Manager",
                "variant_name": "strict",
                "min_version": "8.5.2",
                "parameters": [{"name": "Режим", "is_optional": False}],
            },
            {
                "id": 1,
                "type_name": "Manager",
                "variant_name": "lenient",
                "min_version": "8.5.4",
                "parameters": [{"name": "Режим", "is_optional": True}],
            },
        ]
        extractor.carry_newer_records(ctor_now, ctor_prev, "8.5.1")
        self.assertEqual(
            [
                (extractor.mandatory_count(c["parameters"]), c["min_version"])
                for c in ctor_now["constructors"]
            ],
            [(1, "8.5.2"), (0, "8.5.4")],
        )
        self.assertIsNone(self.refusal(ctor_now, ctor_prev))

    def test_the_gate_keeps_shared_russian_type_owners_apart(self):
        find = member("methods", "Find", "Найти")

        def pair(controls_members, form_items_members):
            return [
                platform_type("Controls", "ЭлементыФормы", controls_members),
                platform_type("FormItems", "ЭлементыФормы", form_items_members),
            ]

        previous = self.facts(("8.3.8", pair(find, "")), ("8.3.27", pair(find, "")))
        moved_owner = self.facts(("8.3.8", pair("", "")), ("8.3.27", pair("", find)))
        self.assertIsNone(self.refusal(moved_owner, previous))

    def test_the_gate_ignores_name_case_and_catches_regressed_new_namesake(self):
        def file_type(ru_name):
            return [platform_type("File", "Файл", member("methods", "Exists", ru_name))]

        previous = self.facts(("8.3.8", file_type("Существует")), ("8.3.27", file_type("Существует")))
        recased = self.facts(("8.3.8", [platform_type("File", "Файл")]), ("8.3.27", file_type("существует")))
        self.assertIn("methods: Файл.Существует moved from 8.3.8 to 8.3.27", self.refusal(recased, previous))

        one = self.facts(
            ("8.3.8", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))]),
            ("8.3.27", [platform_type("Key", "Ключ", member("methods", "Get", "Получить"))]),
        )
        two_new = json.loads(json.dumps(one))
        two_new["methods"] = [
            {**one["methods"][0], "id": 0, "english_name": "Obtain", "min_version": "8.3.27"},
            {**one["methods"][0], "id": 1, "english_name": "Fetch", "min_version": "8.3.8"},
        ]
        self.assertIn("methods: Ключ.Получить moved from 8.3.8 to 8.3.27", self.refusal(two_new, one))


if __name__ == "__main__":
    unittest.main()
