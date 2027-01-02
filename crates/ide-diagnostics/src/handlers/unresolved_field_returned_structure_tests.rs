//! `UnresolvedField` on the structure a function of the same module returns.

use crate::test_utils::{
    check_form_with_form_xml, check_hir_diagnostic, check_hir_diagnostic_with_fixtures,
};
use crate::{Diagnostic, DiagnosticCode};

fn only_unresolved(diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diags.into_iter().filter(|diag| diag.code == DiagnosticCode::UnresolvedField).collect()
}

fn unresolved_fields(code: &str) -> Vec<Diagnostic> {
    only_unresolved(check_hir_diagnostic(code))
}

/// A caller with `body` next to a function `Сведения` with `callee`.
fn module(callee: &str, body: &str) -> String {
    format!(
        "Функция Тест(Условие) Экспорт\n{body}\nКонецФункции\n\n\
         Функция Сведения(Условие = Ложь)\n{callee}\nКонецФункции\n"
    )
}

const RETURNS_PATH: &str = "    Возврат Новый Структура(\"Путь\", \"пример\");";
const DIRECT: &str = "    Возврат Сведения().ПутьОбработки;";
const THROUGH_LOCAL: &str = "    Ответ = Сведения();\n    Возврат Ответ.ПутьОбработки;";

#[track_caller]
fn assert_reported(code: &str) {
    let found = unresolved_fields(code);
    assert_eq!(found.len(), 1, "expected one missing key:\n{code}\n{found:?}");
    assert!(found[0].message.contains("'ПутьОбработки'"), "{}", found[0].message);
}

#[track_caller]
fn assert_silent(code: &str) {
    let found = unresolved_fields(code);
    assert!(found.is_empty(), "the key set is not proven:\n{code}\n{found:?}");
}

#[test]
fn a_missing_key_of_a_returned_constructor_is_reported_with_the_keys_it_has() {
    for (body, text) in
        [(DIRECT, "Сведения().ПутьОбработки"), (THROUGH_LOCAL, "Ответ.ПутьОбработки")]
    {
        let code = module(RETURNS_PATH, body);
        let found = unresolved_fields(&code);
        assert_eq!(found.len(), 1, "{code}\n{found:?}");
        assert_eq!(found[0].message, "Поле 'ПутьОбработки' не найдено у типа 'Структура(Путь)'");
        let range = found[0].range;
        assert_eq!(&code[usize::from(range.start())..usize::from(range.end())], text);
    }
}

#[test]
fn an_existing_key_is_silent_in_any_case() {
    for key in ["ПутьОбработки", "путьобработки"] {
        let callee = format!("    Возврат Новый Структура(\"{key}\", \"пример\");");
        assert_silent(&module(&callee, DIRECT));
        assert_silent(&module(&callee, THROUGH_LOCAL));
    }
}

#[test]
fn the_english_spelling_is_checked_too() {
    let code = "Function Test() Export\n    Return Details().ProcessingPath;\nEndFunction\n\n\
                Function Details()\n    Return New Structure(\"Path\", \"x\");\nEndFunction\n";
    assert_eq!(unresolved_fields(code).len(), 1, "{:?}", unresolved_fields(code));
}

#[test]
fn a_local_extended_by_literal_inserts_is_proven() {
    let callee = "    Данные = Новый Структура;\n    Данные.Вставить(\"Путь\", \"пример\");\n    \
                  Данные.Вставить(\"Имя\", 1);\n    Возврат Данные;";
    assert_reported(&module(callee, DIRECT));
    assert_reported(&module(callee, THROUGH_LOCAL));
    assert_silent(&module(callee, "    Ответ = Сведения();\n    Возврат Ответ.Имя;"));
}

#[test]
fn branches_must_return_the_same_keys() {
    let branches = |second: &str| {
        format!(
            "    Если Условие Тогда\n        Возврат Новый Структура(\"Путь, Имя\", 1, 2);\n    \
             КонецЕсли;\n    Возврат {second};"
        )
    };
    let same = branches("Новый Структура(\"имя, ПУТЬ\")");
    assert_reported(&module(&same, DIRECT));
    assert_reported(&module(&same, THROUGH_LOCAL));
    for other in [
        "Новый Структура(\"Путь\")",
        "Новый Структура(\"Путь, ПутьОбработки\")",
        "Неопределено",
        "Условие",
        "Новый Структура",
        "Новый Соответствие",
        "?(Условие, Новый Структура(\"Путь, Имя\"), Неопределено)",
    ] {
        assert_silent(&module(&branches(other), DIRECT));
        assert_silent(&module(&branches(other), THROUGH_LOCAL));
    }
}

#[test]
fn an_unproven_key_set_of_the_callee_stays_silent() {
    for callee in [
        "    Возврат Новый Структура(Условие);",
        "    Д = Новый Структура(\"Путь\");\n    Д.Вставить(Условие, 1);\n    Возврат Д;",
        "    Д = Новый Структура(\"Путь\");\n    Дополнить(Д);\n    Возврат Д;",
        "    Д = Новый Структура(\"Путь\");\n    Другая = Д;\n    Возврат Д;",
        "    Д = Новый Структура(\"Путь\");\n    Если Условие Тогда\n        \
         Д.Вставить(\"Имя\", 1);\n    КонецЕсли;\n    Возврат Д;",
        "    Д = Новый Структура(\"Путь\");\n    Пока Истина Цикл\n        Если Условие Тогда\n            \
         Возврат Д;\n        КонецЕсли;\n        Д.Вставить(\"ПутьОбработки\", 1);\n    КонецЦикла;\n    \
         Возврат Д;",
        "    Д = Новый Структура(\"Путь\");\n    Для Каждого Д Из Условие Цикл\n    КонецЦикла;\n    \
         Возврат Д;",
        "    Условие = Новый Структура(\"Путь\");\n    Возврат Условие;",
        "    Возврат Ещё();",
    ] {
        assert_silent(&module(callee, DIRECT));
        assert_silent(&module(callee, THROUGH_LOCAL));
    }
}

#[test]
fn a_module_variable_is_not_a_private_structure() {
    let callee = "    Общая = Новый Структура(\"Путь\");\n    Возврат Общая;";
    assert_silent(&format!("Перем Общая;\n\n{}", module(callee, THROUGH_LOCAL)));

    let body = "    Общая = Сведения();\n    Дополнить();\n    Возврат Общая.ПутьОбработки;";
    assert_silent(&format!("Перем Общая;\n\n{}", module(RETURNS_PATH, body)));
}

#[test]
fn a_change_made_by_the_caller_keeps_the_local_silent() {
    for change in [
        "Ответ.Вставить(\"ПутьОбработки\", 1);",
        "Ответ.Вставить(Условие, 1);",
        "Ответ.Удалить(\"Путь\");",
        "Дополнить(Ответ);",
        "Псевдоним = Ответ;",
        "Ответ = Условие;",
        "Если Условие Тогда Ответ = Дополнить(1); КонецЕсли;",
        "Выполнить(\"Ответ.Вставить(\"\"ПутьОбработки\"\", 1)\");",
        "Для Каждого Ответ Из Условие Цикл КонецЦикла;",
    ] {
        let body =
            format!("    Ответ = Сведения();\n    {change}\n    Возврат Ответ.ПутьОбработки;");
        assert_silent(&module(RETURNS_PATH, &body));
    }

    // Neither of these touches the key set.
    for read in ["Ответ.Количество();", "Ответ.Вставить(\"Имя\", 1);", "Х = Ответ.Путь;"]
    {
        let body = format!("    Ответ = Сведения();\n    {read}\n    Возврат Ответ.ПутьОбработки;");
        assert_reported(&module(RETURNS_PATH, &body));
    }
}

#[test]
fn a_name_that_may_hold_another_value_stays_silent() {
    for body in [
        "    Ответ = Условие;\n    Ответ = Сведения();\n    Возврат Ответ.ПутьОбработки;",
        "    Если Условие Тогда\n        Ответ = Сведения();\n    КонецЕсли;\n    \
         Возврат Ответ.ПутьОбработки;",
        "    Ответ = ?(Условие, Сведения(), Сведения());\n    \
         Ответ.Вставить(\"ПутьОбработки\", 1);\n    Возврат Ответ.ПутьОбработки;",
    ] {
        assert_silent(&module(RETURNS_PATH, body));
    }
}

#[test]
fn a_nested_structure_is_left_open() {
    let callee = "    Возврат Новый Структура(\"Путь\", Новый Структура(\"Имя\", 1));";
    for body in [
        "    Ответ = Сведения();\n    Ответ.Путь.Вставить(\"Вид\", 1);\n    Возврат Ответ.Путь.Вид;",
        "    Вложенная = Сведения().Путь;\n    Вложенная.Вставить(\"Вид\", 1);\n    \
         Возврат Вложенная.Вид;",
    ] {
        assert_silent(&module(callee, body));
    }
}

#[test]
fn documentation_neither_hides_a_missing_key_nor_is_overruled() {
    let documented = |keys: &str| {
        format!(
            "Функция Тест() Экспорт\n{THROUGH_LOCAL}\nКонецФункции\n\n// Сведения о пути.\n//\n\
             // Возвращаемое значение:\n//   Структура:\n{keys}Функция Сведения()\n{RETURNS_PATH}\n\
             КонецФункции\n"
        )
    };
    assert_reported(&documented("//    * Путь - Строка - путь.\n"));
    assert_silent(&documented(
        "//    * Путь - Строка - путь.\n//    * ПутьОбработки - Строка - путь обработки.\n",
    ));
    assert_silent(&documented("//    * Путь - Строка - путь.\n//    * Имя - Строка - имя.\n"));
}

#[test]
fn namesakes_under_preprocessor_branches_stay_silent() {
    let code = format!(
        "#Если Сервер Тогда\nФункция Сведения()\n{RETURNS_PATH}\nКонецФункции\n#Иначе\n\
         Функция Сведения()\n    Возврат Новый Структура(\"ПутьОбработки\");\nКонецФункции\n\
         #КонецЕсли\n\nФункция Тест() Экспорт\n{THROUGH_LOCAL}\nКонецФункции\n"
    );
    assert_silent(&code);
}

#[test]
fn mutually_recursive_functions_are_handled() {
    let code = "Функция А(П)\n    Д = Б(П);\n    Х = Д.Нет;\n    \
                Возврат Новый Структура(\"Путь\");\nКонецФункции\n\n\
                Функция Б(П)\n    Д = А(П);\n    Х = Д.Нет;\n    \
                Возврат Новый Структура(\"Имя\");\nКонецФункции\n";
    assert_eq!(unresolved_fields(code).len(), 2, "{:?}", unresolved_fields(code));
}

#[test]
fn a_function_of_another_module_is_not_judged() {
    let fixture = format!(
        "//- /CommonModules/Общий/Ext/Module.bsl\nФункция Сведения() Экспорт\n{RETURNS_PATH}\n\
         КонецФункции\n\n//- /test.bsl\nФункция Тест() Экспорт\n    Ответ = Общий.Сведения();\n    \
         Х = Общий.Сведения().ПутьОбработки;\n    Возврат Ответ.ПутьОбработки;\nКонецФункции\n"
    );
    let found = only_unresolved(check_hir_diagnostic_with_fixtures(&fixture));
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_form_attribute_is_not_a_private_structure() {
    let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <Attributes>
        <Attribute name="Ответ" id="1">
            <Type/>
        </Attribute>
    </Attributes>
</Form>"#;
    let caller = |name: &str| {
        format!(
            "&НаКлиенте\nПроцедура Тест()\n    {name} = Сведения();\n    Дополнить();\n    \
             Х = {name}.ПутьОбработки;\nКонецПроцедуры\n\n&НаКлиенте\nФункция Сведения()\n\
             {RETURNS_PATH}\nКонецФункции\n"
        )
    };
    let attribute = only_unresolved(check_form_with_form_xml(&caller("Ответ"), form_xml));
    assert!(attribute.is_empty(), "{attribute:?}");
    let local = only_unresolved(check_form_with_form_xml(&caller("Локальная"), form_xml));
    assert_eq!(local.len(), 1, "{local:?}");
}

#[test]
fn an_extension_that_replaces_the_function_is_not_judged_by_its_base_text() {
    let base = module(RETURNS_PATH, THROUGH_LOCAL);
    let extension = "&Вместо(\"Сведения\")\nФункция Расш_Сведения(Условие)\n    \
                     Ответ = ПродолжитьВызов(Условие);\n    \
                     Ответ.Вставить(\"ПутьОбработки\", 1);\n    Возврат Ответ;\nКонецФункции\n\n\
                     Функция Расш_Проверка() Экспорт\n    Ответ = Сведения();\n    \
                     Х = Сведения().ПутьОбработки;\n    Возврат Ответ.ПутьОбработки;\nКонецФункции\n";
    let mut builder = test_fixture::CfeFixtureBuilder::new("");
    builder
        .add_base_module("Caller", &base)
        .add_extension("Расш", "")
        .add_extension_module("Расш", "Caller", extension);
    let diagnostics = crate::test_utils::check_cfe_at_with_db(
        "CommonModules/Caller/Ext/Module.bsl",
        extension,
        builder.build(),
        &[],
        crate::DiagnosticsConfig::all_enabled(),
        |_| {},
        |db, ctx| {
            assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
            crate::file_diagnostics(db, ctx.file_id, ctx.config)
        },
    );
    let found = only_unresolved(diagnostics);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_by_value_call_still_opens_a_returned_structure() {
    let helper =
        "\nПроцедура Дополнить(Знач Д)\n    Д.Вставить(\"ПутьОбработки\", 1);\nКонецПроцедуры\n";
    let caller_case = format!(
        "{}{helper}",
        module(
            RETURNS_PATH,
            "    Ответ = Сведения();\n    Дополнить(Ответ);\n    Возврат Ответ.ПутьОбработки;"
        )
    );
    assert_silent(&caller_case);

    let callee_case = format!(
        "{}{helper}",
        module("    Д = Новый Структура(\"Путь\");\n    Дополнить(Д);\n    Возврат Д;", DIRECT,)
    );
    assert_silent(&callee_case);

    let callee_through_local = format!(
        "{}{helper}",
        module(
            "    Д = Новый Структура(\"Путь\");\n    Дополнить(Д);\n    Возврат Д;",
            THROUGH_LOCAL,
        )
    );
    assert_silent(&callee_through_local);
}

#[test]
fn a_by_reference_caller_parameter_is_not_a_private_structure() {
    let code = "Функция Сведения()\n    Возврат Новый Структура(\"Путь\");\nКонецФункции\n\n\
                Функция Проверить(Ответ, ДругоеИмя)\n    Ответ = Сведения();\n    \
                ДругоеИмя.Вставить(\"Имя\", 1);\n    Возврат Ответ.Имя;\nКонецФункции\n\n\
                Процедура Тест()\n    Д = Неопределено;\n    Х = Проверить(Д, Д);\nКонецПроцедуры\n";
    assert_silent(code);
}

#[test]
fn an_exported_application_variable_is_not_a_private_structure() {
    let form_path = "CommonForms/Форма/Ext/Form/Module.bsl";
    let form_src = "&НаКлиенте\nФункция Сведения()\n    ГлобКэш = Новый Структура(\"Путь\");\n    \
                    Возврат ГлобКэш;\nКонецФункции\n\n&НаКлиенте\nПроцедура Тест()\n    \
                    Ответ = Сведения();\n    ГлобКэш.Вставить(\"Имя\", 1);\n    \
                    Х = Ответ.Имя;\n    У = Сведения().Имя;\nКонецПроцедуры\n";
    let found = only_unresolved(crate::test_utils::check_config_files(
        &[
            (
                "Configuration.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><Configuration uuid="00000000-0000-0000-0000-000000000000"><Properties><Name>Тест</Name></Properties><ChildObjects><CommonForm>Форма</CommonForm></ChildObjects></Configuration></MetaDataObject>"#,
            ),
            ("Ext/ManagedApplicationModule.bsl", "Перем ГлобКэш Экспорт;\n"),
            (
                "CommonForms/Форма.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><CommonForm uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Форма</Name><FormType>Managed</FormType></Properties></CommonForm></MetaDataObject>"#,
            ),
            (
                "CommonForms/Форма/Ext/Form.xml",
                r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"/>"#,
            ),
            (form_path, form_src),
        ],
        form_path,
    ));
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn local_callee_resolution_respects_preprocessor_and_variable_namespaces() {
    let mut builder = test_fixture::CfeFixtureBuilder::new("");
    builder.add_base_module_global(
        "Глобальный",
        "Функция Сведения() Экспорт\n    Возврат Новый Структура(\"Имя\", 1);\nКонецФункции\n",
    );
    let src = "#Если Клиент Тогда\nФункция Сведения()\n    Возврат Новый Структура(\"Путь\");\n\
               КонецФункции\n#КонецЕсли\n#Если Сервер Тогда\nПроцедура Тест() Экспорт\n    \
               Ответ = Сведения();\n    Х = Ответ.Имя;\n    У = Сведения().Имя;\nКонецПроцедуры\n#КонецЕсли\n";
    let found = only_unresolved(crate::test_utils::check_with_cfe(src, builder.build()));
    assert!(found.is_empty(), "{found:?}");

    // A local variable of the same name never hides a bare method call in BSL.
    let same_name_var = module(
        RETURNS_PATH,
        "    Сведения = 1;\n    Ответ = Сведения();\n    Возврат Ответ.ПутьОбработки;",
    );
    assert_reported(&same_name_var);
}

#[test]
fn an_insert_after_an_early_return_keeps_the_callee_silent() {
    let callee = "    Д = Новый Структура(\"Путь\");\n    Если Условие Тогда\n        \
                  Возврат Д;\n    КонецЕсли;\n    Д.Вставить(\"Имя\", 1);\n    Возврат Д;";
    assert_silent(&module(callee, DIRECT));
    assert_silent(&module(callee, THROUGH_LOCAL));
}

#[test]
fn a_later_insert_does_not_overwrite_an_earlier_nested_field_read() {
    let callee = "    Возврат Новый Структура(\"Путь\", Новый Структура(\"Имя\", 1));";
    let body = "    Ответ = Сведения();\n    Х = Ответ.Путь.Имя;\n    \
                Ответ.Вставить(\"Путь\", Новый Структура(\"Код\", 2));\n    Возврат Х;";
    assert_silent(&module(callee, body));
}

#[test]
fn a_union_of_structures_with_the_same_keys_is_still_checked() {
    let callee = "    Д = Новый Структура(\"Путь\", 1);\n    Если Условие Тогда\n        \
                  Возврат Д;\n    КонецЕсли;\n    Возврат Новый Структура(\"Путь\", 2);";
    assert_reported(&module(callee, DIRECT));
    assert_reported(&module(callee, THROUGH_LOCAL));
}

#[test]
fn reassigning_a_union_local_to_a_constructor_does_not_overwrite_earlier_reads() {
    let callee = "    Д = Новый Структура(\"Путь\", Новый Структура(\"Имя\", 1));\n    \
                  Если Условие Тогда\n        Возврат Д;\n    КонецЕсли;\n    \
                  Возврат Новый Структура(\"Путь\", Новый Структура(\"Имя\", 2));";
    let body = "    Ответ = Сведения(Условие);\n    Х = Ответ.Путь.Имя;\n    \
                Ответ = Новый Структура;\n    \
                Ответ.Вставить(\"Путь\", Новый Структура(\"Код\", 3));\n    Возврат Х;";
    assert_silent(&module(callee, body));
}

#[test]
fn untracked_union_of_closed_structures_stays_silent_after_insert() {
    let code = "// Возвращаемое значение:\n//   Структура - данные.\nФункция ПолучитьПакет()\n    \
                Обертка = Новый Структура(\"Данные\", Новый Структура(\"Левый,Правый\", \
                Новый Структура(\"Имя\"), Новый Структура(\"Код\")));\n    \
                Пакет = Неопределено;\n    Обертка.Свойство(\"Данные\", Пакет);\n    \
                Возврат Пакет;\nКонецФункции\n\nФункция ПолучитьЭлемент(Знач Флаг)\n    \
                Если Флаг Тогда\n        Возврат ПолучитьПакет().Левый;\n    КонецЕсли;\n    \
                Возврат ПолучитьПакет().Правый;\nКонецФункции\n\nПроцедура Тест(Флаг)\n    \
                Ответ = ПолучитьЭлемент(Флаг);\n    Ответ.Вставить(\"Метка\", 1);\n    \
                Х = Ответ.Метка;\nКонецПроцедуры\n";
    assert_silent(code);
}
