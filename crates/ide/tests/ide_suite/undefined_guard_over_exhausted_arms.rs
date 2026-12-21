//! A value read from a `Соответствие` whose extract carries no return type is typed as the lone
//! `Неопределено`. Inside a branch that proves it is not `Неопределено` there is nothing left to
//! narrow to, and the argument check must not report the stale lone type; outside the branch the
//! value is still `Неопределено` and the report stays.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use vfs::{FileId, FileSet, VfsPath};

fn setup(code: &str) -> (RootDatabaseImpl, FileId) {
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new("/test.bsl"));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, code);
    (db, file_id)
}

/// `(line, message)` of every `TypeMismatch`, lines 0-based.
fn type_mismatch_findings(code: &str) -> Vec<(usize, String)> {
    let (db, file_id) = setup(code);
    let mut found: Vec<(usize, String)> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::TypeMismatch)
            .map(|d| (code[..usize::from(d.range.start())].matches('\n').count(), d.message))
            .collect();
    found.sort();
    found
}

fn assert_silent(code: &str) {
    assert_eq!(type_mismatch_findings(code), Vec::<(usize, String)>::new());
}

fn assert_reported(code: &str) {
    let findings = type_mismatch_findings(code);
    assert!(!findings.is_empty(), "expected a TypeMismatch, found none");
}

#[test]
fn the_then_branch_of_a_not_undefined_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_call_after_an_is_undefined_branch_is_still_reported() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Пропуск = Истина;
    КонецЕсли;
    Результат = СтрСоединить(Адреса, \"; \");
КонецПроцедуры
",
    );
}

#[test]
fn the_else_branch_of_an_is_undefined_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса = Неопределено Тогда
        Пропуск = Истина;
    Иначе
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn the_type_name_spelling_of_the_check_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если ТипЗнч(Адреса) <> Тип(\"Неопределено\") Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_call_after_a_nested_check_inside_an_outer_branch_is_still_reported() {
    assert_reported(
        "\
Процедура Тест(Условие)
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Условие Тогда
        Если Адреса <> Неопределено Тогда
            Пропуск = Истина;
        КонецЕсли;
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn the_body_of_a_not_undefined_loop_is_silent() {
    assert_silent(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Пока Адреса <> Неопределено Цикл
        Результат = СтрСоединить(Адреса, \"; \");
        Прервать;
    КонецЦикла;
КонецПроцедуры
",
    );
}

#[test]
fn a_write_inside_the_guarded_branch_keeps_the_report() {
    // The dataflow answers for the read, so the lexical guard must not override it.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Адреса = Неопределено;
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn control_without_any_check_is_reported() {
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Результат = СтрСоединить(Адреса, \"; \");
КонецПроцедуры
",
    );
}

#[test]
fn control_a_guard_over_a_different_variable_is_reported() {
    assert_reported(
        "\
Процедура Тест(Другая)
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Другая <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_union_keeps_its_present_behaviour_inside_the_check() {
    // `Число | Неопределено` is narrowed by the dataflow already; the lexical repair stays out.
    assert_reported(
        "\
Процедура Тест(Условие)
    Адреса = Неопределено;
    Если Условие Тогда
        Адреса = 1;
    КонецЕсли;
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_reread_before_the_call_inside_the_branch_keeps_the_report() {
    // The check proved the first value; the second read is untested.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Адреса = Хранилище.Получить(\"другой\");
        Результат = СтрСоединить(Адреса, \"; \");
    КонецЕсли;
КонецПроцедуры
",
    );
}

#[test]
fn a_reread_after_the_call_inside_the_branch_keeps_the_report() {
    // Any write in the guarded region refuses, so the order is not told apart: this is the
    // conservative choice, and the report is the one produced without the repair.
    assert_reported(
        "\
Процедура Тест()
    Хранилище = Новый Соответствие;
    Адреса = Хранилище.Получить(\"ключ\");
    Если Адреса <> Неопределено Тогда
        Результат = СтрСоединить(Адреса, \"; \");
        Адреса = Хранилище.Получить(\"другой\");
    КонецЕсли;
КонецПроцедуры
",
    );
}
