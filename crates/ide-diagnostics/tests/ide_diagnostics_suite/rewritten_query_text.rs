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
