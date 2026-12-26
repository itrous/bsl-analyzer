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
}

#[test]
fn rewrite_template_with_comment_between_multiline_segments_matches_query_text() {
    let after = "\tЗапрос.Текст = СтрЗаменить(Запрос.Текст, \"ГДЕ\n// блок\n|\tТ.ПолеОтбора\", \"ГДЕ Т.Ссылка\");\n";
    let code = method(after).replacen("|ГДЕ\n", "|ГДЕ\n// блок\n", 1);
    assert_eq!(unknown_field_count(&code), 0);
}
