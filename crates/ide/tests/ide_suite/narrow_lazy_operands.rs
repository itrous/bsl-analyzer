//! A guard written in one operand of `И` / `ИЛИ` must narrow the operands that follow it.
//!
//! 1C evaluates logical expressions lazily, so the right operand of `А И Б` is reached only when
//! `А` is true and the right operand of `А ИЛИ Б` only when `А` is false. The CFG does not branch
//! inside an expression, so these tests pin the lexical refinement that covers the gap, next to
//! the `Если`-in-`Если` form it must agree with, and next to the shapes that carry NO guarantee.

use hir::{Builders, HirDatabase, InferenceDiagnostic, TypeId};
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

// The parameter is taken by reference: the callee may put another value into the argument.
Функция Сбросить(Индекс) Экспорт
    Возврат Истина;
КонецФункции

Функция Сохранить(Знач Индекс) Экспорт
    Возврат Истина;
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
    assert_eq!(count("    ПервыйОбщийМодуль.Удалить(Индекс);\n"), 1);
}

// A call between the guard and the use may have written the variable back, and then the guard
// describes the value from before it.

const WRITE: &str = "ПервыйОбщийМодуль.Сбросить(Индекс)";
const COPY: &str = "ПервыйОбщийМодуль.Сохранить(Индекс)";
const NUMBER: &str = "ТипЗнч(Индекс) = Тип(\"Число\")";
const NOT_NUMBER: &str = "ТипЗнч(Индекс) <> Тип(\"Число\")";

fn condition(text: &str) -> usize {
    count(&format!("    Если {text} Тогда\n    КонецЕсли;\n"))
}

/// Finding 1 and 2: guard in the first operand, by-reference write in the middle one, use in
/// the third.
#[test]
fn a_by_reference_call_in_the_middle_operand_of_an_and_chain_drops_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И {WRITE} И {USE}")), 1);
}

/// The `ИЛИ` mirror of the chain above.
#[test]
fn a_by_reference_call_in_the_middle_operand_of_an_or_chain_drops_the_guard() {
    assert_eq!(condition(&format!("{NOT_NUMBER} ИЛИ {WRITE} ИЛИ {USE}")), 1);
}

/// The same chain nested to the right: the write sits in the left part of an inner operator the
/// outer guard also reaches.
#[test]
fn a_write_in_the_left_part_of_an_inner_operator_drops_the_outer_guard() {
    assert_eq!(condition(&format!("{NUMBER} И ({WRITE} И {USE})")), 1);
}

/// Finding 3 with the other operator inside: the outer check must not come back because the
/// inner operator's own facts say nothing about the name.
#[test]
fn a_write_in_the_left_part_of_an_inner_or_drops_the_outer_guard() {
    assert_eq!(condition(&format!("{NUMBER} И (Не {WRITE} ИЛИ {USE})")), 1);
}

/// Control on the passing direction: a `Знач` parameter cannot write the argument back.
#[test]
fn a_by_value_call_in_the_middle_operand_keeps_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И {COPY} И {USE}")), 0);
}

/// Control: the call holding the use writes only after its arguments are read, so a guard
/// before it stands even though the parameter is by reference.
#[test]
fn the_call_that_holds_the_use_is_not_a_write_before_it() {
    assert_eq!(condition(&format!("{NUMBER} И {USE}")), 0);
}

/// Control: a write in an operand after the use cannot have happened before it.
#[test]
fn a_by_reference_call_after_the_use_keeps_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И {USE} И {WRITE}")), 0);
}

// The write is placed relative to the check, inside one compound left operand.

/// A write standing BEFORE the check inside the same compound left operand does not touch what
/// the check established.
#[test]
fn a_write_before_the_check_in_the_same_left_operand_keeps_the_guard() {
    assert_eq!(condition(&format!("({WRITE} И {NUMBER}) И {USE}")), 0);
}

/// Pins the other side: a write AFTER the check in the same left operand drops it.
#[test]
fn a_write_after_the_check_in_the_same_left_operand_drops_the_guard() {
    assert_eq!(condition(&format!("({NUMBER} И {WRITE}) И {USE}")), 1);
}

/// A write in the right operand, ahead of the read inside it, drops the guard of the left one.
#[test]
fn a_write_ahead_of_the_read_in_the_right_operand_drops_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И ({WRITE} = Истина) = ({USE})")), 1);
}

/// Control for the walk above: the same expression without the write keeps the guard.
#[test]
fn a_by_value_call_ahead_of_the_read_in_the_right_operand_keeps_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И ({COPY} = Истина) = ({USE})")), 0);
}

/// A call after the read, inside the same right operand, has not happened yet.
#[test]
fn a_write_after_the_read_in_the_right_operand_keeps_the_guard() {
    assert_eq!(condition(&format!("{NUMBER} И ({USE}) = ({WRITE} = Истина)")), 0);
}

// A guard that is not a type check fixes the type of a value that carries no union: in the branch
// of `Индекс = Неопределено` the value IS `Неопределено`, whatever it was typed as before.

/// `Индекс` is a plain `Число`, so nothing in it can lose an arm.
fn plain_body(statements: &str) -> String {
    format!(
        "{MODULE}\n\
//- /test.bsl\n\
Процедура Тест(Флаг)\n\
    Индекс = 5;\n\
{statements}\
КонецПроцедуры\n"
    )
}

fn plain_mismatches(statements: &str) -> Vec<(TypeId, TypeId)> {
    let (db, file_id) = setup(&plain_body(statements));
    mismatches(&db, file_id)
}

fn undefined_type() -> TypeId {
    let (db, _) = setup(&plain_body(""));
    db.undefined()
}

#[test]
fn a_comparison_with_undefined_fixes_the_type_of_a_plain_value() {
    let found = plain_mismatches(&format!(
        "    Если Индекс = Неопределено Тогда\n        Если {USE} Тогда\n        КонецЕсли;\n    КонецЕсли;\n"
    ));
    assert_eq!(found.len(), 1, "the branch holds Неопределено, which a number slot rejects");
    assert_eq!(found[0].1, undefined_type());
}

#[test]
fn a_comparison_with_undefined_in_a_lazy_operand_fixes_the_type_of_a_plain_value() {
    let found = plain_mismatches(&format!(
        "    Если Индекс = Неопределено И {USE} Тогда\n    КонецЕсли;\n"
    ));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, undefined_type());
}

#[test]
fn a_comparison_with_undefined_in_a_ternary_arm_fixes_the_type_of_a_plain_value() {
    let found = plain_mismatches(&format!("    Х = ?(Индекс = Неопределено, {USE}, Ложь);\n"));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, undefined_type());
}

/// Control: a guard on ANOTHER variable changes nothing for a plain value.
#[test]
fn a_comparison_of_another_variable_leaves_a_plain_value_alone() {
    assert!(plain_mismatches(&format!(
        "    Если Флаг = Неопределено И {USE} Тогда\n    КонецЕсли;\n"
    ))
    .is_empty());
    assert!(plain_mismatches(&format!("    Х = ?(Флаг = Неопределено, {USE}, Ложь);\n")).is_empty());
}

/// Control: a plain value under `<> Неопределено` has no `Неопределено` to lose, and the type
/// carried before the check is what stands, in a lazy operand and in a ternary alike.
#[test]
fn an_inequality_with_undefined_leaves_a_plain_value_alone() {
    assert!(plain_mismatches(&format!(
        "    Если Индекс <> Неопределено И {USE} Тогда\n    КонецЕсли;\n"
    ))
    .is_empty());
    assert!(
        plain_mismatches(&format!("    Х = ?(Индекс <> Неопределено, {USE}, Ложь);\n")).is_empty()
    );
}

// A module that declares its own `ТипЗнч` takes the name over from the platform: the call reads
// like a guard but is that function's result, so the operand proves nothing about `Индекс`.

const OWN_TYPE_OF: &str =
    "Функция ТипЗнч(Знач Значение) Экспорт\n    Возврат Истина;\nКонецФункции\n\n";

/// `body` with the module's own `ТипЗнч` ahead of the procedure, or the same module without it.
fn count_with(own: &str, statements: &str) -> usize {
    let text = body(statements).replace("//- /test.bsl\n", &format!("//- /test.bsl\n{own}"));
    let (db, file_id) = setup(&text);
    mismatches(&db, file_id).len()
}

#[test]
fn a_module_type_of_function_in_a_lazy_operand_proves_nothing_about_the_value() {
    let statements = format!("    Если {NUMBER} И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count_with(OWN_TYPE_OF, &statements), 1, "the module's call narrowed");
}

/// Control: the same module without its own `ТипЗнч` narrows, so the fixture reaches the guard.
#[test]
fn the_same_lazy_operand_without_a_module_type_of_function_narrows_the_value() {
    let statements = format!("    Если {NUMBER} И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count_with("", &statements), 0);
}

/// The `ИЛИ` mirror reaches the same code through the negated check.
#[test]
fn a_module_type_of_function_in_a_lazy_or_proves_nothing_about_the_value() {
    let statements = format!("    Если {NOT_NUMBER} ИЛИ {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(count_with(OWN_TYPE_OF, &statements), 1);
    assert_eq!(count_with("", &statements), 0);
}

#[test]
fn a_module_type_of_function_in_a_ternary_condition_proves_nothing_about_the_value() {
    let statements = format!("    Х = ?({NUMBER}, {USE}, Ложь);\n");
    assert_eq!(count_with(OWN_TYPE_OF, &statements), 1, "the module's call narrowed");
}

/// Control: the same ternary without its own `ТипЗнч` narrows its arm.
#[test]
fn the_same_ternary_without_a_module_type_of_function_narrows_the_value() {
    let statements = format!("    Х = ?({NUMBER}, {USE}, Ложь);\n");
    assert_eq!(count_with("", &statements), 0);
}

#[test]
fn a_by_ref_write_before_the_read_cancels_an_enclosing_if_narrowing() {
    let statements = format!(
        "    Если {NUMBER} Тогда\n        Если ПервыйОбщийМодуль.Сбросить(Индекс) И {USE} Тогда\n        КонецЕсли;\n    КонецЕсли;\n"
    );
    assert_eq!(
        count(&statements),
        1,
        "by-ref write in lhs must cancel the enclosing CFG narrowing"
    );

    let control = format!(
        "    Если {NUMBER} Тогда\n        Если ПервыйОбщийМодуль.Сохранить(Индекс) И {USE} Тогда\n        КонецЕсли;\n    КонецЕсли;\n"
    );
    assert_eq!(count(&control), 0, "by-val call in lhs must preserve the enclosing CFG narrowing");
}

#[test]
fn a_by_ref_write_in_ternary_condition_cancels_enclosing_narrowing_in_both_arms() {
    let statements = format!(
        "    Если {NUMBER} Тогда\n        Х = ?(ПервыйОбщийМодуль.Сбросить(Индекс), {USE}, Ложь);\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 1);

    let control = format!(
        "    Если {NUMBER} Тогда\n        Х = ?(ПервыйОбщийМодуль.Сохранить(Индекс), {USE}, Ложь);\n    КонецЕсли;\n"
    );
    assert_eq!(count(&control), 0);
}

#[test]
fn a_write_in_the_then_arm_of_a_ternary_does_not_cancel_narrowing_in_the_else_arm() {
    let statements = format!(
        "    Если {NUMBER} И ?(Флаг, ПервыйОбщийМодуль.Сбросить(Индекс), {USE}) Тогда\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0, "the sibling ternary arm never runs before the else arm");
}

#[test]
fn a_by_ref_write_in_the_right_operand_does_not_cancel_a_read_in_the_left_operand() {
    let statements = format!(
        "    Если {NUMBER} Тогда\n        Если {USE} И ПервыйОбщийМодуль.Сбросить(Индекс) Тогда\n        КонецЕсли;\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 0, "the right operand runs only after the left one");
}

#[test]
fn a_trailing_non_raising_assignment_in_try_does_not_flow_into_except() {
    assert!(
        plain_mismatches(
            "    Попытка\n        Р = 1 / 0;\n        Индекс = Неопределено;\n    Исключение\n        ПервыйОбщийМодуль.Удалить(Индекс);\n    КонецПопытки;\n"
        )
        .is_empty(),
        "assignment after the last raising statement never completes on the exception path"
    );
    assert_eq!(
        plain_mismatches(
            "    Попытка\n        Индекс = Неопределено;\n        Р = 1 / 0;\n    Исключение\n        ПервыйОбщийМодуль.Удалить(Индекс);\n    КонецПопытки;\n"
        )
        .len(),
        1,
        "assignment before a raising statement must reach the exception handler"
    );
}

#[test]
fn an_argumentless_call_cancels_module_var_narrowing_in_lazy_operands_and_cfg() {
    let text = format!(
        "{MODULE}\n\
//- /test.bsl\n\
Перем Индекс;\n\
Функция УстановитьИндекс()\n\
    Индекс = 1;\n\
    Возврат Истина;\n\
КонецФункции\n\
Процедура Тест()\n\
    Если Индекс = Неопределено И УстановитьИндекс() И {USE} Тогда\n\
    КонецЕсли;\n\
КонецПроцедуры\n"
    );
    let (db, id) = setup(&text);
    assert!(
        mismatches(&db, id).is_empty(),
        "an argumentless call between check and read cancels narrowing of a module variable"
    );

    let cfg_text = format!(
        "{MODULE}\n\
//- /test.bsl\n\
Перем Индекс;\n\
Процедура УстановитьИндекс()\n\
    Индекс = 1;\n\
КонецПроцедуры\n\
Процедура Тест()\n\
    Если Индекс = Неопределено Тогда\n\
        УстановитьИндекс();\n\
        Р = ПервыйОбщийМодуль.Удалить(Индекс);\n\
    КонецЕсли;\n\
КонецПроцедуры\n"
    );
    let (db, id) = setup(&cfg_text);
    assert!(
        mismatches(&db, id).is_empty(),
        "an argumentless call in the branch cancels CFG narrowing of a module variable"
    );
}

#[test]
fn a_module_function_shadowing_a_builtin_uses_its_own_by_ref_passing() {
    let own = "Функция ЗначениеЗаполнено(П) Экспорт\n    П = Неопределено;\n    Возврат Истина;\nКонецФункции\n\n";
    let statements =
        format!("    Если {NUMBER} И ЗначениеЗаполнено(Индекс) И {USE} Тогда\n    КонецЕсли;\n");
    assert_eq!(
        count_with(own, &statements),
        1,
        "shadowed builtin taking its parameter by reference must cancel the earlier check"
    );
}

#[test]
fn a_by_ref_write_in_for_lower_bound_cancels_narrowing_in_upper_bound() {
    let statements = format!(
        "    Если {NUMBER} Тогда\n        Для Сч = ?(ПервыйОбщийМодуль.Сбросить(Индекс), 1, 2) По ПервыйОбщийМодуль.Удалить(Индекс) Цикл\n        КонецЦикла;\n    КонецЕсли;\n"
    );
    assert_eq!(count(&statements), 1, "lower bound runs before upper bound");

    let control = format!(
        "    Если {NUMBER} Тогда\n        Для Сч = ?(ПервыйОбщийМодуль.Сохранить(Индекс), 1, 2) По ПервыйОбщийМодуль.Удалить(Индекс) Цикл\n        КонецЦикла;\n    КонецЕсли;\n"
    );
    assert_eq!(count(&control), 0, "by-val lower bound preserves narrowing in upper bound");
}

#[test]
fn a_user_property_method_taking_by_val_does_not_cancel_narrowing() {
    let text = body(
        "    Если ТипЗнч(Индекс) = Тип(\"Число\") Тогда\n\
         \tР = ПервыйОбщийМодуль.Свойство(\"К\", Индекс);\n\
         \tПервыйОбщийМодуль.Удалить(Индекс);\n\
         КонецЕсли;\n",
    )
    .replace(
        "//- /test.bsl",
        "Функция Свойство(Знач Ключ, Знач Результат) Экспорт\n    Возврат Истина;\nКонецФункции\n//- /test.bsl",
    );
    let (db, id) = setup(&text);
    assert!(
        mismatches(&db, id).is_empty(),
        "a resolved user Свойство taking its second parameter by value must preserve narrowing"
    );
}

#[test]
fn a_write_in_a_dead_preprocessor_branch_does_not_cancel_cfg_narrowing() {
    let statements = format!(
        "    Если {NUMBER} Тогда\n\
         #Если Сервер И Не Сервер Тогда\n\
         \tПервыйОбщийМодуль.Сбросить(Индекс);\n\
         #КонецЕсли\n\
         \tПервыйОбщийМодуль.Удалить(Индекс);\n\
         КонецЕсли;\n"
    );
    assert_eq!(
        count(&statements),
        0,
        "a call in a dead preprocessor branch must not drop live CFG narrowing"
    );
}

#[test]
fn a_local_shadowing_a_common_module_does_not_borrow_its_by_val_passing() {
    use hir::HirDatabase;

    let text = format!(
        "{MODULE}\n\
         Функция Свойство(Знач Ключ, Знач Результат) Экспорт\n\
         \tВозврат Истина;\n\
         КонецФункции\n\
         //- /test.bsl\n\
         Процедура Тест(Х, ПервыйОбщийМодуль)\n\
         \tПервыйОбщийМодуль = Новый Структура(\"К\", Новый Массив);\n\
         \tЕсли ТипЗнч(Х) = Тип(\"Структура\") Тогда\n\
         \t\tДля Н = 1 По 2 Цикл\n\
         \t\t\tЕсли Н = 2 Тогда\n\
         \t\t\t\tА = Х.ВГраница();\n\
         \t\t\tКонецЕсли;\n\
         \t\t\tПервыйОбщийМодуль.Свойство(\"К\", Х);\n\
         \t\tКонецЦикла;\n\
         \tКонецЕсли;\n\
         КонецПроцедуры\n"
    );
    let (db, id) = setup(&text);
    assert!(
        !db.infer(id).diagnostics.iter().any(|(_, d)| matches!(
            d,
            hir::InferenceDiagnostic::UnresolvedMethodCall { method_name, .. }
                if method_name.as_str() == "ВГраница"
        )),
        "a parameter shadowing a common module must not inherit the common module's Знач parameter passing"
    );
}

#[test]
fn negated_mobile_app_preprocessor_branch_keeps_unmodified_mobile_path() {
    let text = "    Индекс = Неопределено;\n\
                #Если Не МобильноеПриложениеКлиент Тогда\n\
                \tИндекс = 1;\n\
                #КонецЕсли\n\
                \tПервыйОбщийМодуль.Удалить(Индекс);\n";
    assert_eq!(
        plain_mismatches(text).len(),
        1,
        "in a config-less file, MobileAppClient skips #Если Не МобильноеПриложениеКлиент so Индекс can remain Неопределено"
    );
}

#[test]
fn local_var_in_preproc_branch_shadows_module_var_for_lazy_argument_check() {
    use hir::Builders;

    let text = format!(
        "{MODULE}\n\
//- /test.bsl\n\
Перем Индекс;\n\
Функция Сменить()\n\
    Индекс = 1;\n\
    Возврат Истина;\n\
КонецФункции\n\
Процедура Тест()\n\
#Если Сервер Тогда\n\
    Перем Индекс;\n\
    Если Индекс = Неопределено И Сменить() И {USE} Тогда\n\
    КонецЕсли;\n\
#КонецЕсли\n\
КонецПроцедуры\n"
    );
    let (db, id) = setup(&text);
    let got = mismatches(&db, id);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1, db.undefined());
}

#[test]
fn common_module_dead_by_val_overload_does_not_mask_live_by_ref_overload() {
    use hir::HirDatabase;

    let text = format!(
        "{MODULE}\n\
#Если Сервер И Не Сервер Тогда\n\
Процедура Сменить(Знач П) Экспорт\n\
КонецПроцедуры\n\
#КонецЕсли\n\
Процедура Сменить(П) Экспорт\n\
    П = Новый Массив;\n\
КонецПроцедуры\n\
//- /test.bsl\n\
Процедура Тест(Х)\n\
    Если ТипЗнч(Х) = Тип(\"Структура\") Тогда\n\
        Для Н = 1 По 2 Цикл\n\
            Если Н = 2 Тогда\n\
                А = Х.ВГраница();\n\
            КонецЕсли;\n\
            ПервыйОбщийМодуль.Сменить(Х);\n\
        КонецЦикла;\n\
    КонецЕсли;\n\
КонецПроцедуры\n"
    );
    let (db, id) = setup(&text);
    assert!(
        !db.infer(id).diagnostics.iter().any(|(_, d)| matches!(
            d,
            hir::InferenceDiagnostic::UnresolvedMethodCall { method_name, .. }
                if method_name.as_str() == "ВГраница"
        )),
        "dead #Если Сервер И Не Сервер Знач overload in a common module must not mask live by-ref overload"
    );
}

#[test]
fn unreachable_nested_server_mode_does_not_emit_lazy_operand_type_mismatch() {
    let statements = format!(
        "#Если Сервер Тогда\n\
         #Если Не Сервер Тогда\n\
         \tЕсли Индекс = Неопределено И {USE} Тогда\n\
         \tКонецЕсли;\n\
         #КонецЕсли\n\
         #КонецЕсли\n"
    );
    assert!(
        plain_mismatches(&statements).is_empty(),
        "lazy operand inside unreachable #Если Сервер / #Если Не Сервер must not report TypeMismatch"
    );
}

#[test]
fn method_wrapped_in_contradictory_server_preproc_does_not_emit_lazy_operand_type_mismatch() {
    let text = format!(
        "{MODULE}\n\
//- /test.bsl\n\
#Если Сервер Тогда\n\
#Если Не Сервер Тогда\n\
Процедура Тест(Флаг)\n\
    Индекс = 5;\n\
    Если Индекс = Неопределено И {USE} Тогда\n\
    КонецЕсли;\n\
КонецПроцедуры\n\
#КонецЕсли\n\
#КонецЕсли\n"
    );
    let (db, id) = setup(&text);
    assert!(
        mismatches(&db, id).is_empty(),
        "a method wrapped in #Если Сервер / #Если Не Сервер is unreachable in every mode"
    );
}

#[test]
fn not_undefined_guard_after_by_ref_call_does_not_resurrect_pre_call_undefined() {
    let own = "Функция Подготовить(П)\n    П = 1;\n    Возврат Истина;\nКонецФункции\n\n";
    let statements = format!(
        "    Индекс = Неопределено;\n    Если Подготовить(Индекс) И Индекс <> Неопределено И {USE} Тогда\n    КонецЕсли;\n"
    );
    assert_eq!(
        count_with(own, &statements),
        0,
        "after Подготовить(Индекс) rebinds Индекс, Индекс <> Неопределено must not fall back to pre-call Неопределено"
    );
}

#[test]
fn mobile_runtime_in_mixed_preproc_method_is_not_dropped_during_narrowing() {
    let text = format!(
        "{MODULE}\n\
//- /test.bsl\n\
#Если ВебКлиент Или МобильноеПриложениеКлиент Тогда\n\
Процедура Тест()\n\
    Индекс = Неопределено;\n\
    #Если Не МобильноеПриложениеКлиент Тогда\n\
    Индекс = 5;\n\
    #КонецЕсли\n\
    {USE};\n\
КонецПроцедуры\n\
#КонецЕсли\n"
    );
    let (db, id) = setup(&text);
    assert_eq!(
        mismatches(&db, id).len(),
        1,
        "on the МобильноеПриложениеКлиент path Индекс stays Неопределено and must report TypeMismatch"
    );
}
