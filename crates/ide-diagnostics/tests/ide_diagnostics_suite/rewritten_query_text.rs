//! A query text that the module rewrites from itself before running it is a template: the names
//! the literal spells are not the names the platform sees, so a verdict about them is not a fact.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

const DESIGNER_FIXTURE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");

/// The codes the whole-file route reports for `code`, which is a module of the designer fixture.
fn codes(code: &str) -> Vec<DiagnosticCode> {
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::default();
    let file_id = FileId(0);
    file_set.insert(file_id, VfsPath::new(format!("{DESIGNER_FIXTURE}/Ext/SessionModule.bsl")));
    let source_root_id = SourceRootId(0);
    db.set_source_root(source_root_id, SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, source_root_id);
    db.set_file_text(file_id, code);
    let configuration_path_input = ide_db::metadata::ConfigurationPathInput::new(
        &db,
        PathBuf::from(DESIGNER_FIXTURE).to_string_lossy().to_string(),
        0,
    );
    let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));
    let config = DiagnosticsConfig::all_enabled();
    let ctx = DiagnosticsContext::new(&config, file_id, &provider);
    ide_diagnostics::diagnostics(&ctx).into_iter().map(|d| d.code).collect()
}

const LITERAL: &str = "\"ВЫБРАТЬ ПЕРВЫЕ 1\n\t\t|\tТ.Ссылка КАК Ссылка\n\t\t|ИЗ\n\t\t|\tСправочник.Справочник1 КАК Т\n\t\t|ГДЕ\n\t\t|\tТ.ПолеОтбора = &Значение\"";

fn method(after_literal: &str) -> String {
    format!(
        "Функция Проба(ИмяРеквизита, Значение)\n\n\tЗапрос = Новый Запрос;\n\tЗапрос.Текст =\n\t\t{LITERAL};\n{after_literal}\
         \tЗапрос.УстановитьПараметр(\"Значение\", Значение);\n\tВозврат Запрос.Выполнить().Пустой();\n\nКонецФункции"
    )
}

fn unknown_field_count(code: &str) -> usize {
    codes(code).iter().filter(|c| **c == DiagnosticCode::UnknownFieldInQuery).count()
}

const REPLACE: &str =
    "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Т.ПолеОтбора\", \"Т.\" + ИмяРеквизита);\n";

#[test]
fn a_rewritten_text_is_not_judged_by_its_placeholder() {
    assert_eq!(unknown_field_count(&method(REPLACE)), 0);
}

#[test]
fn the_same_method_without_the_rewrite_still_reports_the_field() {
    assert_eq!(unknown_field_count(&method("")), 1);
}

#[test]
fn a_wrong_field_in_a_method_that_rewrites_nothing_is_reported() {
    let unrelated = "\tДругой = СтрЗаменить(\"а\", \"а\", \"б\");\n";
    assert_eq!(unknown_field_count(&method(unrelated)), 1);
}

#[test]
fn the_shape_decides_not_the_function_name() {
    let append = "\tЗапрос.Текст = Запрос.Текст + \" УПОРЯДОЧИТЬ ПО Т.Ссылка\";\n";
    assert_eq!(unknown_field_count(&method(append)), 0);
    let custom = "\tЗапрос.Текст = Подстановка(Запрос.Текст, ИмяРеквизита);\n";
    assert_eq!(unknown_field_count(&method(custom)), 0);
}

#[test]
fn a_rewrite_in_a_nested_branch_still_makes_the_literal_a_template() {
    let branch = format!("\tЕсли ИмяРеквизита <> \"\" Тогда\n\t{REPLACE}\tКонецЕсли;\n");
    assert_eq!(unknown_field_count(&method(&branch)), 0);
}

#[test]
fn a_fresh_literal_replaces_the_text_and_is_checked_normally() {
    let fresh = "\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Справочник1 КАК Т\";\n";
    assert_eq!(unknown_field_count(&method(fresh)), 1, "the first literal is dead and wrong");
}

#[test]
fn a_rewrite_reading_another_holder_does_not_count() {
    let other = "\tДругой = СтрЗаменить(Значение, \"а\", \"б\");\n\tДругой = СтрЗаменить(Другой, \"а\", \"б\");\n";
    assert_eq!(unknown_field_count(&method(other)), 1);
}

#[test]
fn a_missing_source_is_not_reported_for_a_rewritten_text_either() {
    let template = "Функция Проба(Имя)\n\tЗапрос = Новый Запрос;\n\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.НетТакого КАК Т\";\n\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"НетТакого\", Имя);\n\tВозврат Запрос;\nКонецФункции";
    assert!(!codes(template).contains(&DiagnosticCode::QueryToMissingMetadata));
    let without = template.replace(
        "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"НетТакого\", Имя);\n",
        "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Ссылка\", Имя);\n\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.НетТакого КАК Т\";\n",
    );
    assert!(codes(&without).contains(&DiagnosticCode::QueryToMissingMetadata));
}

#[test]
fn style_findings_survive_the_rewrite() {
    let template = "Функция Проба(Имя)\n\tЗапрос = Новый Запрос;\n\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Справочник1 КАК Т ОБЪЕДИНИТЬ ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Справочник1 КАК Т\";\n\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Ссылка\", Имя);\n\tВозврат Запрос;\nКонецФункции";
    assert!(codes(template).contains(&DiagnosticCode::UnionAll));
}

#[test]
fn a_query_executed_before_rewrite_is_still_reported() {
    let before = format!(
        "\tЗапрос.УстановитьПараметр(\"Значение\", Значение);\n\tЗапрос.Выполнить();\n{REPLACE}"
    );
    assert_eq!(unknown_field_count(&method(&before)), 1);
}

#[test]
fn a_rewrite_in_an_exclusive_else_branch_does_not_hide_then_branch() {
    let code = format!(
        "Процедура Тест(Флаг, ИмяРеквизита, Значение)\n\
         \tЗапрос = Новый Запрос;\n\
         \tЕсли Флаг Тогда\n\
         \t\tЗапрос.Текст = {LITERAL};\n\
         \tИначе\n\
         \t\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Справочник1 КАК Т\";\n\
         \t{REPLACE}\
         \tКонецЕсли;\n\
         \tЗапрос.УстановитьПараметр(\"Значение\", Значение);\n\
         \tЗапрос.Выполнить();\n\
         КонецПроцедуры"
    );
    assert_eq!(unknown_field_count(&code), 1);
}

#[test]
fn overwrite_before_rewrite_inside_nested_branch_does_not_hide_original() {
    let branch = format!(
        "\tЕсли ИмяРеквизита <> \"\" Тогда\n\
         \t\tЗапрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Справочник1 КАК Т\";\n\
         \t{REPLACE}\
         \tКонецЕсли;\n"
    );
    assert_eq!(unknown_field_count(&method(&branch)), 1);
}

#[test]
fn a_noop_str_replace_does_not_hide_the_query() {
    // Wrong case: StrReplace is case-sensitive in 1C.
    let wrong_case =
        "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Т.полеотбора\", \"Т.Ссылка\");\n";
    assert_eq!(unknown_field_count(&method(wrong_case)), 1);

    // Identical search and replacement strings.
    let identical =
        "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Т.ПолеОтбора\", \"Т.ПолеОтбора\");\n";
    assert_eq!(unknown_field_count(&method(identical)), 1);

    // Empty search string.
    let empty_search = "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"\", \"Т.Ссылка\");\n";
    assert_eq!(unknown_field_count(&method(empty_search)), 1);

    // Self-assignment and empty concatenation.
    assert_eq!(unknown_field_count(&method("\tЗапрос.Текст = Запрос.Текст;\n")), 1);
    assert_eq!(unknown_field_count(&method("\tЗапрос.Текст = Запрос.Текст + \"\";\n")), 1);
}

#[test]
fn constructor_initial_text_rewritten_later_is_a_template() {
    let code = r#"Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Ч ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 2 КАК Ч, 3 КАК Доп");
    Запрос.Текст = СтрЗаменить(Запрос.Текст, ", 3 КАК Доп", "");
    Запрос.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(code).contains(&DiagnosticCode::UnionFieldCountMismatch));
}

fn union_mismatch(query: &str, rest: &str) -> bool {
    codes(&format!(
        "Функция Проба(Запрос, Замены, Поля)\n\
         \tТекст = \"{query}\";\n\
         \t{rest}\n\
         \tВозврат Новый Запрос(Текст);\n\
         КонецФункции"
    ))
    .contains(&DiagnosticCode::UnionFieldCountMismatch)
}

const FIELD_LISTS: &str = "ВЫБРАТЬ 1 КАК Код, &Остальные ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ &Поля";

#[test]
fn a_parameter_the_module_replaces_is_not_one_column() {
    for rest in [
        "Запрос.Текст = СтрЗаменить(Запрос.Текст, \"&Поля\", Поля);",
        "Замены.Вставить(\"&Поля\", Поля);",
        "Замены.Вставить(\"&Остальные,\", \"\");",
        "Замены.Вставить(\", &Остальные\", \"\");",
    ] {
        assert!(!union_mismatch(FIELD_LISTS, rest), "{rest}");
    }
}

#[test]
fn a_parameter_the_module_gives_a_value_is_one_column() {
    for rest in [
        "",
        "Запрос.УстановитьПараметр(\"Поля\", Поля);",
        "Замены.Вставить(\"&ПоляОтбора\", Поля);",
        "Замены.Вставить(\"&поля\", Поля);",
        "Замены.Вставить(\"&Поля МЕЖДУ 1 И 2\", Поля);",
        "КонецФункции\nФункция Другая(Замены, Поля, Текст)\nЗамены.Вставить(\"&Поля\", Поля);",
    ] {
        assert!(union_mismatch(FIELD_LISTS, rest), "{rest}");
    }
}

#[test]
fn a_placeholder_outside_the_field_list_does_not_change_the_count() {
    let two = "ВЫБРАТЬ 1 КАК Код, 2 КАК Имя ОБЪЕДИНИТЬ ВСЕ";
    let replaced = "Замены.Вставить(\"&Поля\", Поля);";
    for query in ["ВЫБРАТЬ 1 ГДЕ &Поля", "ВЫБРАТЬ &Поля КАК Код", "ВЫБРАТЬ (&Поля).Код"]
    {
        assert!(union_mismatch(&format!("{two} {query}"), replaced), "{query}");
    }
}

#[test]
fn a_placeholder_inside_a_derived_table_expanded_by_asterisk_silences_the_count() {
    let code = r#"Функция Проба()
    Текст = "ВЫБРАТЬ Т.* ИЗ (ВЫБРАТЬ &Поля) КАК Т ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 3 КАК Код, 4 КАК Имя";
    Возврат Новый Запрос(СтрЗаменить(Текст, "&Поля", "1 КАК Код, 2 КАК Имя"));
КонецФункции"#;
    assert!(!codes(code).contains(&DiagnosticCode::UnionFieldCountMismatch));
}

#[test]
fn module_code_query_does_not_pick_up_placeholders_from_methods() {
    let code = r#"Процедура Другая(Замены)
    Замены.Вставить("&Поля", "1, 2");
КонецПроцедуры
Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Код, 2 КАК Имя ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ &Поля");
Запрос.УстановитьПараметр("Поля", 3);
Запрос.Выполнить();"#;
    assert!(codes(code).contains(&DiagnosticCode::UnionFieldCountMismatch));

    let unexecuted = r#"Процедура Другая(Замены)
    Замены.Вставить("&Поля", "1, 2");
КонецПроцедуры
Текст = "ВЫБРАТЬ 1 КАК Код, 2 КАК Имя ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ &Поля";"#;
    assert!(codes(unexecuted).contains(&DiagnosticCode::UnionFieldCountMismatch));
}

#[test]
fn a_concat_piece_of_the_query_itself_is_not_a_replacement_placeholder() {
    let code = r#"Функция Проба()
    Текст = "ВЫБРАТЬ 1 КАК Код, 2 КАК Имя ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ " + "&Поля";
    Возврат Новый Запрос(Текст);
КонецФункции"#;
    assert!(codes(code).contains(&DiagnosticCode::UnionFieldCountMismatch));
}

#[test]
fn duplicate_alias_is_suppressed_when_rewritten() {
    let code = r#"Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ 1 КАК Ч ИЗ Справочник.Справочник1 КАК Т, Справочник.Справочник1 КАК Т";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, ", Справочник.Справочник1 КАК Т", ", Справочник.Справочник1 КАК Б");
    Запрос.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(code).contains(&DiagnosticCode::DuplicateAliasInQuery));
}

#[test]
fn dynamic_concat_suppresses_union_and_truncated_section_but_keeps_complete_missing_source() {
    let union_concat = r#"Процедура Тест()
    Доп = ", 4 AS Y";
    З = Новый Запрос("SELECT 1 AS X, 2 AS Y UNION ALL SELECT 3 AS X" + Доп);
    З.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(union_concat).contains(&DiagnosticCode::UnionFieldCountMismatch));

    let truncated_ts = r#"Процедура Тест()
    Суффикс = "1";
    З = Новый Запрос("ВЫБРАТЬ Ссылка КАК Ссылка ИЗ Справочник.Справочник1.ТабличнаяЧасть" + Суффикс);
    З.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(truncated_ts).contains(&DiagnosticCode::QueryToMissingMetadata));

    let complete_missing = r#"Процедура Тест()
    Хвост = " УПОРЯДОЧИТЬ ПО Т.Ссылка";
    З = Новый Запрос("ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.НетТакого КАК Т" + Хвост);
    З.Выполнить();
КонецПроцедуры"#;
    assert!(codes(complete_missing).contains(&DiagnosticCode::QueryToMissingMetadata));

    let truncated_field = r#"Процедура Тест()
    Суффикс = "1";
    З = Новый Запрос("ВЫБРАТЬ 1 КАК Поле1 ПОМЕСТИТЬ ВТ; ВЫБРАТЬ Т.Поле1 КАК Х ИЗ ВТ КАК Т ГДЕ Т.Поле" + Суффикс);
    З.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(truncated_field).contains(&DiagnosticCode::UnknownFieldInQuery));
}

#[test]
fn bilingual_text_property_preproc_and_chained_str_replace_are_unified() {
    let bilingual =
        "\tЗапрос.Text = StrReplace(Запрос.Text, \"Т.ПолеОтбора\", \"Т.\" + ИмяРеквизита);\n";
    assert_eq!(unknown_field_count(&method(bilingual)), 0);

    let preproc_all_branches =
        format!("#Если Сервер Тогда\n{REPLACE}#Иначе\n{REPLACE}#КонецЕсли\n");
    assert_eq!(unknown_field_count(&method(&preproc_all_branches)), 0);

    let preproc_partial_branch = format!("#Если Сервер Тогда\n{REPLACE}#КонецЕсли\n");
    assert_eq!(unknown_field_count(&method(&preproc_partial_branch)), 1);

    let chained = "\tЗапрос.Текст = СтрЗаменить(СтрЗаменить(Запрос.Текст, \"НЕТ_ТАКОГО\", \"Х\"), \"Т.ПолеОтбора\", \"Т.\" + ИмяРеквизита);\n";
    assert_eq!(unknown_field_count(&method(chained)), 0);

    let chained_noop = "\tЗапрос.Текст = СтрЗаменить(СтрЗаменить(Запрос.Текст, \"НЕТ_1\", \"Х\"), \"НЕТ_2\", \"У\");\n";
    assert_eq!(unknown_field_count(&method(chained_noop)), 1);

    let two_step = "\tНовыйТекст = СтрЗаменить(Запрос.Текст, \"Т.ПолеОтбора\", \"Т.\" + ИмяРеквизита);\n\tЗапрос.Текст = НовыйТекст;\n";
    assert_eq!(unknown_field_count(&method(two_step)), 0);

    let english_ctor = r#"Function Probe(FieldName, Value)
    Q = New Query("SELECT TOP 1 T.Ref AS Ref FROM Catalog.Справочник1 AS T WHERE T.FilterField = &Value");
    Q.Text = StrReplace(Q.Text, "T.FilterField", "T." + FieldName);
    Q.SetParameter("Value", Value);
    Return Q.Execute().IsEmpty();
EndFunction"#;
    assert_eq!(unknown_field_count(english_ctor), 0);
}

#[test]
fn rewriting_a_copy_or_other_branch_does_not_hide_executed_original() {
    let copy_rewrite =
        format!("\tКопия = Запрос.Текст;\n{}", REPLACE.replace("Запрос.Текст", "Копия"));
    assert_eq!(unknown_field_count(&method(&copy_rewrite)), 1);

    let ctor_before_rewrite = r#"Процедура Тест()
    ТекстЗапроса = "ВЫБРАТЬ Т.ПолеОтбора ИЗ Справочник.Справочник1 КАК Т";
    Запрос1 = Новый Запрос(ТекстЗапроса);
    ТекстЗапроса = СтрЗаменить(ТекстЗапроса, "Т.ПолеОтбора", "Т.Ссылка");
    Запрос1.Выполнить();
КонецПроцедуры"#;
    assert_eq!(unknown_field_count(ctor_before_rewrite), 1);

    let branch_exec_vs_rewrite = format!(
        "Процедура Тест(Флаг, ИмяРеквизита, Значение)\n\
         \tЗапрос = Новый Запрос;\n\
         \tЗапрос.Текст = {LITERAL};\n\
         \tЕсли Флаг Тогда\n\
         \t\tЗапрос.Выполнить();\n\
         \tИначе\n\
         \t{REPLACE}\
         \tКонецЕсли;\n\
         КонецПроцедуры"
    );
    assert_eq!(unknown_field_count(&branch_exec_vs_rewrite), 1);
}

#[test]
fn initial_concat_assembly_and_rhs_exec_during_self_rewrite() {
    let concat_literal = method(REPLACE).replace(
        LITERAL,
        r#""ВЫБРАТЬ ПЕРВЫЕ 1 Т.Ссылка КАК Ссылка ИЗ " + "Справочник.Справочник1 КАК Т ГДЕ Т.ПолеОтбора = &Значение""#,
    );
    assert_eq!(unknown_field_count(&concat_literal), 0);

    // Executing the query while computing its own rewrite runs the original unrewritten text.
    let rhs_exec = format!(
        "Процедура Тест(Значение)\n\
         \tЗапрос = Новый Запрос;\n\
         \tЗапрос.Текст = {LITERAL};\n\
         \tЗапрос.УстановитьПараметр(\"Значение\", Значение);\n\
         \tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"Т.ПолеОтбора\", ?(Запрос.Выполнить().Пустой(), \"Т.Ссылка\", \"Т.Ссылка\"));\n\
         КонецПроцедуры"
    );
    assert_eq!(unknown_field_count(&rhs_exec), 1);

    let rhs_exec_in_custom_arg = format!(
        "Процедура Тест(Значение)\n\
         \tЗапрос = Новый Запрос;\n\
         \tЗапрос.Текст = {LITERAL};\n\
         \tЗапрос.УстановитьПараметр(\"Значение\", Значение);\n\
         \tЗапрос.Текст = Подстановка(Запрос.Текст, Запрос.Выполнить());\n\
         КонецПроцедуры"
    );
    assert_eq!(unknown_field_count(&rhs_exec_in_custom_arg), 1);

    let nested_left_concat = r#"Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Ч ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 2 КАК Ч, 3 КАК Доп");
    Запрос.Текст = Лев(Запрос.Текст, СтрДлина(Запрос.Текст) - СтрДлина(", 3 КАК Доп")) + " ";
    Запрос.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(nested_left_concat).contains(&DiagnosticCode::UnionFieldCountMismatch));

    let wrapped_string_left =
        nested_left_concat.replace("Лев(", "Строка(Лев(").replace(" + \" \";", ") + \" \";");
    assert!(!codes(&wrapped_string_left).contains(&DiagnosticCode::UnionFieldCountMismatch));

    let wrapped_arg = "\tЗапрос.Текст = Подстановка(Обернуть(Запрос.Текст), ИмяРеквизита);\n";
    assert_eq!(unknown_field_count(&method(wrapped_arg)), 0);

    let copy_arg = "\tКопия = Запрос.Текст;\n\tЗапрос.Текст = Подстановка(Запрос.Текст, Копия);\n";
    assert_eq!(unknown_field_count(&method(copy_arg)), 1);

    let copy_ternary_arg = "\tБыло = Запрос.Текст;\n\tСтало = Было;\n\tСтало = СтрЗаменить(Стало, \"Т.ПолеОтбора\", \"Т.Ссылка\");\n\tЗапрос.Текст = Подстановка(Запрос.Текст, ?(ИмяРеквизита = \"\", Было, Стало));\n";
    assert_eq!(unknown_field_count(&method(copy_ternary_arg)), 1);

    let left_copy_executed = format!(
        "\tКопия = Новый Запрос(Лев(Запрос.Текст, 1000));\n\tКопия.УстановитьПараметр(\"Значение\", Значение);\n\tКопия.Выполнить();\n{REPLACE}"
    );
    assert_eq!(unknown_field_count(&method(&left_copy_executed)), 1);

    let ternary_custom =
        "\tЗапрос.Текст = ?(ИмяРеквизита <> \"\", Подстановка(Запрос.Текст), \"ВЫБРАТЬ 1 КАК Ч\");\n";
    assert_eq!(unknown_field_count(&method(ternary_custom)), 0);

    let byref_query_helper = r#"Функция ИмяПоля()
    Возврат "Т.Ссылка";
КонецФункции
Процедура Тест(Запрос)
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.ПолеОтбора ИЗ Справочник.Справочник1 КАК Т";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "Т.ПолеОтбора", ИмяПоля());
    Запрос.Выполнить();
КонецПроцедуры"#;
    assert_eq!(unknown_field_count(byref_query_helper), 0);

    let byref_query_string_inspect = r#"Функция ИмяПоля()
    Возврат "Т.ПолеОтбора";
КонецФункции
Процедура Тест(Запрос)
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.ПолеОтбора ИЗ Справочник.Справочник1 КАК Т";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, ИмяПоля(), ?(СтрДлина(Строка(Запрос.Текст)) > 0, "Т.Ссылка", "Т.Код"));
    Запрос.Выполнить();
КонецПроцедуры"#;
    assert_eq!(unknown_field_count(byref_query_string_inspect), 0);

    let byref_var_checked_after_call = r#"Функция Подставить(Текст)
    Возврат СтрЗаменить(Текст, "Т.ПолеОтбора", "Т.Ссылка");
КонецФункции
Функция Проверить(Знач Текст)
    З = Новый Запрос(Текст);
    Возврат З.Выполнить().Пустой();
КонецФункции
Процедура Тест(ТекстЗапроса)
    ТекстЗапроса = "ВЫБРАТЬ Т.ПолеОтбора ИЗ Справочник.Справочник1 КАК Т";
    ТекстЗапроса = Строка(Подставить(ТекстЗапроса)) + ?(Проверить(ТекстЗапроса), " ", "");
КонецПроцедуры"#;
    assert_eq!(unknown_field_count(byref_var_checked_after_call), 1);

    let byref_query_exec_after_helper = byref_query_helper.replace(
        r#""Т.ПолеОтбора", ИмяПоля()"#,
        r#"ИмяПоля(), ?(Запрос.Выполнить().Пустой(), "Т.Ссылка", "Т.Ссылка")"#,
    );
    assert_eq!(unknown_field_count(&byref_query_exec_after_helper), 1);

    let byref_query_else_call = r#"Функция ИмяПоля()
    Возврат "Т.Ссылка";
КонецФункции
Процедура Тест(Запрос, Флаг)
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.ПолеОтбора ИЗ Справочник.Справочник1 КАК Т";
    Если Флаг Тогда
        Запрос.Текст = СтрЗаменить(Запрос.Текст, "Т.ПолеОтбора", ИмяПоля());
    Иначе
        ПостороннийВызов();
    КонецЕсли;
КонецПроцедуры"#;
    assert_eq!(unknown_field_count(byref_query_else_call), 1);
}

#[test]
fn many_table_refs_in_large_sibling_query_do_not_exhaust_scan_budget() {
    let tables =
        (0..24).map(|i| format!("Справочник.Справочник1 КАК Т{i}")).collect::<Vec<_>>().join(", ");
    let extra = format!(
        "\tШаблон = \"ВЫБРАТЬ 0{}ИЗ {tables}\";\n{}",
        " ".repeat(50_000),
        "\tШаблон = СтрЗаменить(Шаблон, \"0\", \"00\");\n".repeat(16),
    );
    assert_eq!(unknown_field_count(&method(&format!("{extra}{REPLACE}"))), 0);

    let fields = (0..12).map(|i| format!("&П{i:02} КАК Ф{i}")).collect::<Vec<_>>().join(", ");
    let steps: String =
        (0..12).map(|i| format!("\tШ = СтрЗаменить(Ш, \"&П{i:02}\", \"1\");\n")).collect();
    let repeated_params = (0..12).map(|i| format!("&П{i:02} ")).collect::<String>().repeat(16);
    for (label, comment) in [
        (
            "12k_repeated",
            format!("{repeated_params}{}", "a".repeat(12_000 - repeated_params.len())),
        ),
        ("32k_plain", "a".repeat(32_768)),
    ] {
        let code = method(&format!(
            "{REPLACE}\tШ = \"ВЫБРАТЬ {fields} // {comment}\n|ИЗ {tables} ДЛЯ ИЗМЕНЕНИЯ\";\n{steps}\tВторой = Новый Запрос(Ш);\n",
        ));
        assert_eq!(unknown_field_count(&code), 0, "case={label}");
    }

    let absent_steps: String =
        (0..64).map(|i| format!("\tШ = СтрЗаменить(Ш, \"&П{i}\", \"1\");\n")).collect();
    let long_comment = format!("// {}\n|", "a".repeat(2_000)).repeat(36);
    let long_absent = method(&format!(
        "{REPLACE}\tШ = \"ВЫБРАТЬ 1 {long_comment}ИЗ Справочник.Справочник1 ДЛЯ ИЗМЕНЕНИЯ\";\n{absent_steps}\tВторой = Новый Запрос(Ш);\n",
    ));
    assert_eq!(unknown_field_count(&long_absent), 0);

    let incomplete_where = r#"Процедура Тест()
    Хвост = " = 1";
    З = Новый Запрос("ВЫБРАТЬ 1 КАК Код ПОМЕСТИТЬ ВТ; ВЫБРАТЬ Т.Код ИЗ ВТ КАК Т ГДЕ Т.Код" + Хвост);
    З.Выполнить();
КонецПроцедуры"#;
    assert!(!codes(incomplete_where).contains(&DiagnosticCode::QueryTypeMismatch));

    let in_subquery_placeholder = r#"Функция Проба()
    Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Справочник1 КАК Т ГДЕ (Т.Код, Т.Наименование) В (ВЫБРАТЬ &Поля ИЗ Справочник.Справочник1 КАК С)";
    Возврат Новый Запрос(СтрЗаменить(Текст, "&Поля", "С.Код, С.Наименование"));
КонецФункции"#;
    assert!(!codes(in_subquery_placeholder).contains(&DiagnosticCode::InSubqueryFieldCountMismatch));

    let in_lhs_placeholder = r#"Функция Проба()
    Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Справочник1 КАК Т ГДЕ &Ключ В (ВЫБРАТЬ С.Код, С.Наименование ИЗ Справочник.Справочник1 КАК С)";
    Возврат Новый Запрос(СтрЗаменить(Текст, "&Ключ", "(Т.Код, Т.Наименование)"));
КонецФункции"#;
    assert!(!codes(in_lhs_placeholder).contains(&DiagnosticCode::InSubqueryFieldCountMismatch));

    let in_lhs_map_placeholder = r#"Функция Проба(Замены, Ключ)
    Текст = "ВЫБРАТЬ Т.Код ИЗ Справочник.Справочник1 КАК Т ГДЕ &Ключ В (ВЫБРАТЬ С.Код, С.Наименование ИЗ Справочник.Справочник1 КАК С)";
    Замены.Вставить("&Ключ", Ключ);
    Возврат Новый Запрос(Текст);
КонецФункции"#;
    assert!(!codes(in_lhs_map_placeholder).contains(&DiagnosticCode::InSubqueryFieldCountMismatch));

    let grouping_modified_copy = r#"Функция Проба()
    Текст = "ВЫБРАТЬ 1 КАК Код ПОМЕСТИТЬ ВТ; ВЫБРАТЬ Т.Код КАК Код, КОЛИЧЕСТВО(*) КАК Всего ИЗ ВТ КАК Т";
    Возврат Новый Запрос(СтрЗаменить(Текст, "Т.Код", "МАКСИМУМ(Т.Код)"));
КонецФункции"#;
    assert!(!codes(grouping_modified_copy).contains(&DiagnosticCode::QueryGroupingError));
}
