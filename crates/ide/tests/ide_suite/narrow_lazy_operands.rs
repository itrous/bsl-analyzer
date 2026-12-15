//! A guard written in one operand of `И` / `ИЛИ` must narrow the operands that follow it.
//!
//! 1C evaluates logical expressions lazily, so the right operand of `А И Б` is reached only when
//! `А` is true and the right operand of `А ИЛИ Б` only when `А` is false. The CFG does not branch
//! inside an expression, so these tests pin the lexical refinement that covers the gap, next to
//! the `Если`-in-`Если` form it must agree with, and next to the shapes that carry NO guarantee.

use hir::{HirDatabase, InferenceDiagnostic, TypeId};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use test_fixture::Fixture;
use vfs::FileId;

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

fn setup(fixture_text: &str) -> (RootDatabaseImpl, FileId) {
    let fixture = Fixture::parse(fixture_text);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    for (file_id, file) in &fixture.files {
        file_set.insert(*file_id, file.path.clone());
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for (file_id, file) in &fixture.files {
        db.set_file_source_root(*file_id, SourceRootId(0));
        db.set_file_text(*file_id, &file.content);
    }
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    let test_file = fixture
        .files
        .iter()
        .find(|(_, f)| f.path.as_path().to_string_lossy().ends_with("/test.bsl"))
        .map(|(id, _)| *id)
        .expect("fixture must contain /test.bsl");
    (db, test_file)
}

fn mismatches(db: &RootDatabaseImpl, file_id: FileId) -> Vec<(TypeId, TypeId)> {
    db.arg_diagnostics(file_id)
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::TypeMismatch { expected, actual, .. } => {
                Some((*expected, *actual))
            }
            _ => None,
        })
        .collect()
}

// `Найти` is left undocumented: a union the documentation gave fits a slot of one
// member, so only a computed `Число | Неопределено` keeps the unguarded use reporting.
const MODULE: &str = r#"
//- /CommonModules/ПервыйОбщийМодуль/Ext/Module.bsl
Функция Найти(Условие = Ложь) Экспорт
    Если Условие Тогда
        Возврат 1;
    КонецЕсли;
    Возврат Неопределено;
КонецФункции

// Параметры:
//   Индекс - Число - индекс
Функция Удалить(Индекс) Экспорт
    Возврат Индекс;
КонецФункции
"#;

/// `Индекс` is `Число | Неопределено`; `Удалить(Индекс)` is the use that wants a number.
fn body(statements: &str) -> String {
    format!(
        "{MODULE}\n\
//- /test.bsl\n\
Процедура Тест(Флаг)\n\
    Индекс = ПервыйОбщийМодуль.Найти();\n\
{statements}\
КонецПроцедуры\n"
    )
}

fn count(statements: &str) -> usize {
    let (db, file_id) = setup(&body(statements));
    mismatches(&db, file_id).len()
}

const USE: &str = "ПервыйОбщийМодуль.Удалить(Индекс) <> 0";

// Runs 1 and 3 of the report: they were already silent and must stay so.

#[test]
fn run_1_negated_type_check_with_a_plain_comparison_is_silent() {
    assert_eq!(
        count("    Если ТипЗнч(Индекс) <> Тип(\"Число\") ИЛИ Индекс < 1 Тогда\n    КонецЕсли;\n"),
        0
    );
}

#[test]
fn run_3_nested_statements_are_silent() {
    let statements = format!(
        "    Если ТипЗнч(Индекс) = Тип(\"Число\") Тогда\n        Если {USE} Тогда\n        КонецЕсли;\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0);
}

// Run 2: the third operand of an `ИЛИ` chain whose first operand excludes the other type.

#[test]
fn run_2_third_operand_of_an_or_chain_sees_the_negated_type_check() {
    let statements = format!(
        "    Если ТипЗнч(Индекс) <> Тип(\"Число\") ИЛИ Индекс < 1 ИЛИ {USE} Тогда\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0, "the operand is reached only for a number");
}

#[test]
fn second_operand_of_an_or_sees_the_negated_type_check() {
    let statements =
        format!("    Если ТипЗнч(Индекс) <> Тип(\"Число\") ИЛИ {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 0);
}

// Run 4: the same guarantee, positive check joined by `И`.

#[test]
fn run_4_right_operand_of_an_and_sees_the_positive_type_check() {
    let statements =
        format!("    Если ТипЗнч(Индекс) = Тип(\"Число\") И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 0, "the operand is reached only for a number");
}

#[test]
fn third_operand_of_an_and_chain_sees_the_first_guard() {
    let statements = format!(
        "    Если ТипЗнч(Индекс) = Тип(\"Число\") И Индекс < 100 И {USE} Тогда\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0);
}

#[test]
fn undefined_guards_reach_the_following_operands_too() {
    assert_eq!(
        count(&format!("    Если Индекс <> Неопределено И {USE} Тогда\n    КонецЕсли;\n")),
        0
    );
    assert_eq!(
        count(&format!("    Если Индекс = Неопределено ИЛИ {USE} Тогда\n    КонецЕсли;\n")),
        0
    );
}

#[test]
fn a_guard_inside_a_nested_group_reaches_the_operand_after_it() {
    // `И` binds tighter than `ИЛИ`: the use is the right operand of the `И`, which is itself
    // the right operand of the `ИЛИ`, so it sees both `Индекс <> Неопределено` (the `Или` left
    // side false) and the number check (the `И` left side true).
    let statements = format!(
        "    Если Индекс = Неопределено ИЛИ ТипЗнч(Индекс) = Тип(\"Число\") И {USE} Тогда\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0);
}

// Sensitivity: shapes that carry NO guarantee must keep reporting. Without these the tests
// above would pass on a build that silences every operand after a guard.

#[test]
fn positive_check_joined_by_or_does_not_guard_the_right_operand() {
    // Reached when the type did NOT match, i.e. exactly when the value is not a number.
    let statements =
        format!("    Если ТипЗнч(Индекс) = Тип(\"Число\") ИЛИ {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 1);
}

#[test]
fn negated_check_joined_by_and_does_not_guard_the_right_operand() {
    let statements =
        format!("    Если ТипЗнч(Индекс) <> Тип(\"Число\") И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 1);
}

#[test]
fn an_operand_before_the_guard_is_not_guarded_by_it() {
    let statements =
        format!("    Если {USE} И ТипЗнч(Индекс) = Тип(\"Число\") Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 1);
}

#[test]
fn a_guard_under_a_false_and_proves_nothing_about_its_parts() {
    // `Флаг И Индекс = Неопределено` being false says nothing about `Индекс`: the right operand
    // of the `ИЛИ` is reached when `Флаг` is false just as well.
    let statements =
        format!("    Если Флаг И Индекс = Неопределено ИЛИ {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 1);
}

#[test]
fn a_guard_on_another_variable_does_not_guard_the_use() {
    let statements =
        format!("    Если ТипЗнч(Флаг) = Тип(\"Число\") И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count(&statements), 1);
}

#[test]
fn a_use_outside_any_logical_expression_still_reports() {
    assert_eq!(count(&format!("    ПервыйОбщийМодуль.Удалить(Индекс);\n")), 1);
}
