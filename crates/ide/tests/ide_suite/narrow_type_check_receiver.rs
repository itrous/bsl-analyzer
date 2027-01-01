//! `ТипЗнч(Х) = Тип("Т")` fixes the type of `Х` inside its branch, whatever `Т` is.
//!
//! A type name that cannot be lowered is a gap in resolution, and a gap must never surface as a
//! stale type: the type `Х` carried before the check stays out of a branch whose own condition
//! rules it out. These tests pin that for the method-call diagnostic, next to a control that
//! keeps a genuine miss on a resolvable type reportable.

use hir::{HirDatabase, InferenceDiagnostic};
use ide_db::base_db::{RootQueryDb, SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

fn has_platform_data() -> bool {
    !bsl_platform::PlatformDataInner::instance().all_methods().is_empty()
}

/// The object module of a data processor: `ЭтотОбъект` is typed there.
fn setup(text: &str) -> (RootDatabaseImpl, FileId) {
    let path =
        designer_fixture_path().join("DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl");
    let file_id = FileId::from_raw(1);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    file_set.insert(file_id, VfsPath::new(path.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, text);
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    (db, file_id)
}

fn unresolved(text: &str) -> Vec<String> {
    let (db, file_id) = setup(text);
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::UnresolvedMethodCall { method_name, receiver_name, .. } => {
                Some(format!("{} у {}", method_name.as_str(), receiver_name.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// The report on `КлиентБанк_HQS`: the source is defaulted to the object itself, then
/// checked to be form data, and the `Свойство` call sits under that check.
fn defaulted_source(type_name: &str, call: &str) -> String {
    format!(
        r#"
Процедура Тест() Экспорт
    ОбъектИсточникДанных = Неопределено;
    Если ОбъектИсточникДанных = Неопределено Тогда
        ОбъектИсточникДанных = ЭтотОбъект;
    КонецЕсли;
    ЗначениеСвойства = Неопределено;
    Если ТипЗнч(ОбъектИсточникДанных) = Тип("{type_name}") Тогда
        Если ОбъектИсточникДанных.{call} Тогда
            Сообщить("есть");
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
"#
    )
}

const PROPERTY_CALL: &str = r#"Свойство("Организация", ЗначениеСвойства)"#;

#[test]
fn form_data_check_does_not_keep_the_type_of_the_defaulting_assignment() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&defaulted_source("ДанныеФормыСтруктура", PROPERTY_CALL));
    assert!(got.is_empty(), "the branch is form data, not the object: {got:?}");
}

/// The control of the repro: without the defaulting assignment nothing stale exists.
#[test]
fn without_the_defaulting_assignment_nothing_is_reported() {
    if !has_platform_data() {
        return;
    }
    let text = defaulted_source("ДанныеФормыСтруктура", PROPERTY_CALL)
        .replace("        ОбъектИсточникДанных = ЭтотОбъект;\n", "        Сообщить(\"-\");\n");
    let got = unresolved(&text);
    assert!(got.is_empty(), "{got:?}");
}

/// A name nothing can lower is a gap, and the object's own type must not stand in for it.
#[test]
fn an_unresolvable_type_name_does_not_keep_the_previous_type() {
    if !has_platform_data() {
        return;
    }
    let got =
        unresolved(&defaulted_source("НесуществующийТипДляПроверки", "НесуществующийМетод()"));
    assert!(got.is_empty(), "the receiver is of an unknown type here: {got:?}");
}

/// Sensitivity: the branch fixes the type to a resolvable one that lacks the method, and the
/// miss is real. A fix that merely silenced the check would lose it.
#[test]
fn a_real_miss_on_a_resolvable_checked_type_is_still_reported() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&defaulted_source("Структура", "НесуществующийМетод()"));
    assert_eq!(
        got,
        vec!["НесуществующийМетод у Структура".to_string()],
        "the miss is on the checked type, not on the stale one"
    );
}

/// Sensitivity on the other side: outside any type check the object's own type stands.
#[test]
fn without_the_check_a_miss_on_the_object_is_still_reported() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест() Экспорт
    ОбъектИсточникДанных = ЭтотОбъект;
    ОбъектИсточникДанных.НесуществующийМетод();
КонецПроцедуры
"#;
    let got = unresolved(text);
    assert_eq!(got.len(), 1, "{got:?}");
}

/// A rewrite inside the branch makes the value another one: the check says nothing about it.
#[test]
fn a_rewrite_inside_the_checked_branch_leaves_the_assigned_type_standing() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест() Экспорт
    Источник = Неопределено;
    Если ТипЗнч(Источник) = Тип("ДанныеФормыСтруктура") Тогда
        Источник = ЭтотОбъект;
        Источник.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    let got = unresolved(text);
    assert_eq!(got.len(), 1, "the object assigned inside the branch is not form data: {got:?}");
}

fn unresolved_with_narrowing(text: &str, enabled: bool) -> Vec<String> {
    let (mut db, file_id) = setup(text);
    db.set_type_narrowing_enabled(enabled);
    db.infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::UnresolvedMethodCall { method_name, receiver_name, .. } => {
                Some(format!("{} у {}", method_name.as_str(), receiver_name.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// The switch that turns narrowing off must reach the receiver typing too: with it off, the
/// stale type of the defaulting assignment stands and the call is reported again.
#[test]
fn the_narrowing_switch_off_restores_the_stale_receiver_type() {
    if !has_platform_data() {
        return;
    }
    let text = defaulted_source("ДанныеФормыСтруктура", PROPERTY_CALL);
    let on = unresolved_with_narrowing(&text, true);
    assert!(on.is_empty(), "control: with narrowing on the call is typed by the check: {on:?}");

    let off = unresolved_with_narrowing(&text, false);
    assert_eq!(off.len(), 1, "with narrowing off the check no longer types the receiver: {off:?}");
}

fn parameter_under_check(call: &str) -> String {
    format!(
        r#"
Процедура Тест(Параметр) Экспорт
    Если ТипЗнч(Параметр) = Тип("Структура") Тогда
        Параметр.{call};
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// A parameter has no definition that establishes a type, which used to let the branch guard
/// silence every miss; the type the check proved is authoritative regardless.
#[test]
fn a_miss_on_a_proven_type_is_reported_for_an_untyped_parameter() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&parameter_under_check("НесуществующийМетод()"));
    assert_eq!(got, vec!["НесуществующийМетод у Структура".to_string()], "{got:?}");
}

#[test]
fn an_existing_method_on_a_proven_type_stays_silent_for_an_untyped_parameter() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&parameter_under_check(r#"Вставить("Ключ", 1)"#));
    assert!(got.is_empty(), "{got:?}");
}

/// A check that names the type inference already holds must not flatten it: the query result
/// carries its columns, and the bare checked type has none, so the selection read under the
/// check would lose its projection.
#[test]
fn a_confirming_check_keeps_the_columns_of_a_query_result() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест() Экспорт
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Поле");
    Результат = Запрос.Выполнить();
    Если ТипЗнч(Результат) = Тип("РезультатЗапроса") Тогда
        Выборка = Результат.Выбрать();
    КонецЕсли;
КонецПроцедуры
"#;
    let (db, file_id) = setup(text);
    let ty = db.infer(file_id).var_types.get("выборка").copied().expect("выборка is inferred");
    let facade = hir::Type::from_id(&db, file_id, ty);
    assert!(
        facade.is_query_projection(),
        "the selection must keep the columns of the query result the check confirmed"
    );
}

/// The receiver is fixed by the check, and `Изменить` may take `Х` by reference; the callee is
/// declared per test.
fn rewrite_source(branch: &str, otherwise: &str, callee: &str) -> String {
    format!(
        r#"
{callee}

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("ДанныеФормыСтруктура") Тогда
{branch}
    Иначе
{otherwise}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

const BY_REF_CALLEE: &str = "Процедура Изменить(Параметр)\nКонецПроцедуры";
const BY_VAL_CALLEE: &str = "Процедура Изменить(Знач Параметр)\nКонецПроцедуры";
const USE: &str = "        Х.Свойство(\"Организация\", Значение);";

/// A write in the sibling branch cannot reach the read, so it does not undo the check.
#[test]
fn a_write_in_a_sibling_branch_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let text = rewrite_source(USE, "        Изменить(Х);", BY_REF_CALLEE);
    let got = unresolved(&text);
    assert!(got.is_empty(), "the sibling branch writes a value this branch never sees: {got:?}");
}

/// Control for the sibling case: the same write placed before the read in the checked branch
/// does reach it, and the receiver is typed by its definition again.
#[test]
fn a_by_reference_call_before_the_use_in_the_same_branch_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("        Изменить(Х);\n{USE}");
    let got = unresolved(&rewrite_source(&branch, "        Сообщить(\"-\");", BY_REF_CALLEE));
    assert_eq!(got.len(), 1, "the callee may have replaced the checked value: {got:?}");
}

/// Control on the passing direction: a `Знач` parameter cannot write the argument back.
#[test]
fn a_by_value_call_before_the_use_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("        Изменить(Х);\n{USE}");
    let got = unresolved(&rewrite_source(&branch, "        Сообщить(\"-\");", BY_VAL_CALLEE));
    assert!(got.is_empty(), "a by-value parameter leaves the checked value alone: {got:?}");
}

/// A write before the `Если` is what the condition tested, so it leaves the fact standing.
#[test]
fn a_by_reference_call_before_the_check_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let text = rewrite_source(USE, "        Сообщить(\"-\");", BY_REF_CALLEE)
        .replace("    Х = ЭтотОбъект;\n", "    Х = ЭтотОбъект;\n    Изменить(Х);\n");
    let got = unresolved(&text);
    assert!(got.is_empty(), "the check tested the value after the call: {got:?}");
}

/// The assignment half: a definition made inside the branch before the read is another value.
#[test]
fn an_assignment_before_the_use_in_the_same_branch_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("        Х = ЭтотОбъект;\n{USE}");
    let got = unresolved(&rewrite_source(&branch, "        Сообщить(\"-\");", BY_VAL_CALLEE));
    assert_eq!(got.len(), 1, "the object assigned inside the branch is not form data: {got:?}");
}

const LOOP_OVER_X: &str =
    "        Для Каждого Х Из Метаданные.Справочники Цикл\n            Сообщить(\"-\");\n        КонецЦикла;";
const LOOP_OVER_OTHER: &str =
    "        Для Каждого Элемент Из Метаданные.Справочники Цикл\n            Сообщить(\"-\");\n        КонецЦикла;";
const MISS: &str = "        Х.НесуществующийМетод();";
const MISS_ON_CHECKED_TYPE: &str = "НесуществующийМетод у Структура";

/// The receiver is fixed to `Структура`, which lacks the method, so a report that names
/// `Структура` is the narrowing standing; a loop that rebinds the name leaves the receiver
/// with a definition inference cannot type, and a miss on it is unprovable.
fn loop_source(branch: &str, otherwise: &str) -> String {
    rewrite_source(branch, otherwise, BY_VAL_CALLEE).replace("ДанныеФормыСтруктура", "Структура")
}

/// A loop variable's definition carries a binding, not a statement, so reaching definitions
/// cannot say it sits inside the branch; the loop itself is what rebinds the name.
#[test]
fn a_loop_binding_the_name_before_the_use_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("{LOOP_OVER_X}\n{MISS}");
    let got = unresolved(&loop_source(&branch, "        Сообщить(\"-\");"));
    assert!(got.is_empty(), "the loop replaced the checked value: {got:?}");
}

/// Control: a loop binding another name leaves the checked value alone.
#[test]
fn a_loop_binding_another_name_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("{LOOP_OVER_OTHER}\n{MISS}");
    let got = unresolved(&loop_source(&branch, "        Сообщить(\"-\");"));
    assert_eq!(got, vec![MISS_ON_CHECKED_TYPE.to_string()], "the check still fixes the type");
}

/// Control: a loop over the name in the sibling branch is not on the path to the read.
#[test]
fn a_loop_in_a_sibling_branch_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&loop_source(MISS, LOOP_OVER_X));
    assert_eq!(got, vec![MISS_ON_CHECKED_TYPE.to_string()], "the sibling loop is never entered");
}

fn reference_check(init: &str, call: &str) -> String {
    format!(
        r#"
Процедура Тест() Экспорт
    Х = {init};
    Если ТипЗнч(Х) = Тип("СправочникСсылка.Справочник1") Тогда
        Х.{call};
    КонецЕсли;
КонецПроцедуры
"#
    )
}

const REFERENCE_MISS: &str = "НесуществующийМетод у СправочникСсылка.Справочник1";

/// `Null` is assignable to every reference type, but a check proving the reference does not
/// prove the value is `Null`: the checked type replaces it and the missing method is reported.
#[test]
fn a_null_arm_does_not_confirm_a_reference_check() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&reference_check("Null", "НесуществующийМетод()"));
    assert_eq!(got, vec![REFERENCE_MISS.to_string()], "{got:?}");
}

/// Control: a receiver that really is the reference type reports the same method once, so the
/// fixture reaches the check and the method is genuinely missing.
#[test]
fn a_receiver_of_the_reference_type_reports_the_same_miss() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&reference_check(
        "Справочники.Справочник1.ПустаяСсылка()",
        "НесуществующийМетод()",
    ));
    assert_eq!(got, vec![REFERENCE_MISS.to_string()], "{got:?}");
}

fn query_result_under_check(type_name: &str) -> String {
    format!(
        r#"
Процедура Тест() Экспорт
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Поле");
    Результат = Запрос.Выполнить();
    До = Результат;
    Если ТипЗнч(Результат) = Тип("{type_name}") Тогда
        Копия = Результат;
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// The type the IDE surface reads for the second `Результат` (the one inside the branch).
fn branch_result_is_projection(text: &str) -> bool {
    let (db, file_id) = setup(text);
    let root = db.parse(file_id).syntax_node();
    let mut seen = std::collections::HashSet::new();
    let node = root
        .descendants()
        .filter(|n| n.kind() == syntax::SyntaxKind::EXPR && n.text() == "Результат")
        .filter(|n| seen.insert(n.text_range()))
        .last()
        .expect("the branch reads Результат");
    let sema = hir::Semantics::new(&db);
    let facade = hir::Type::from_id(&db, file_id, sema.type_of_expr(file_id, &node));
    matches!(facade.kind(), hir::TypeKind::QueryResult(facet) if facet.projection.is_some())
}

/// The CFG/IDE path keeps the columns of a query result a check confirms, as inference does.
#[test]
fn a_confirming_check_keeps_the_projection_on_the_ide_surface() {
    if !has_platform_data() {
        return;
    }
    assert!(branch_result_is_projection(&query_result_under_check("РезультатЗапроса")));
}

/// Control: a check against a different type leaves no projection standing.
#[test]
fn a_check_against_another_type_leaves_no_projection_on_the_ide_surface() {
    if !has_platform_data() {
        return;
    }
    assert!(!branch_result_is_projection(&query_result_under_check("Структура")));
}

const REASSIGNED: &str = "    Х = Новый Структура;\n";

fn reassigned_under_inequality(reassign: &str) -> String {
    format!(
        r#"
Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Сообщить(Х);
{reassign}    Если Х <> Неопределено Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// The type of the `Х` that starts at the byte offset `marker` plus `shift` in `text`.
fn type_of_name_after(text: &str, marker: &str, shift: usize) -> hir::TypeId {
    let (db, file_id) = setup(text);
    let start = text.find(marker).expect("marker is in the source") + shift;
    let node = db
        .parse(file_id)
        .syntax_node()
        .descendants()
        .find(|n| {
            n.kind() == syntax::SyntaxKind::EXPR
                && n.text() == "Х"
                && usize::from(n.text_range().start()) == start
        })
        .expect("the name is an expression at the marker");
    hir::Semantics::new(&db).type_of_expr(file_id, &node)
}

/// The first typed read of the name is the bootstrap and carries the first assignment's type; an
/// untyped right-hand side then drops the flow entry, so only the bootstrap still names it. A
/// `<> Неопределено` check cannot subtract anything from it and must not pin it: the name in the
/// branch is of the type the second assignment gave it.
#[test]
fn an_inequality_check_does_not_pin_the_bootstrap_type_of_a_reassigned_name() {
    if !has_platform_data() {
        return;
    }
    let text = reassigned_under_inequality(REASSIGNED);
    let first = type_of_name_after(&text, "Сообщить(Х)", "Сообщить(".len());
    let before_check = type_of_name_after(&text, "Если Х <>", "Если ".len());
    let in_branch = type_of_name_after(&text, "А = Х;", "А = ".len());
    assert_ne!(in_branch, first, "the branch carries the first assignment's type");
    assert_eq!(in_branch, before_check, "the check changed the type the name had before it");
}

/// Control: without the second assignment the flow entry stands, the branch names the first
/// type, and the fixture does reach the narrowing.
#[test]
fn an_inequality_check_keeps_the_flow_type_of_a_name_assigned_once() {
    if !has_platform_data() {
        return;
    }
    let text = reassigned_under_inequality("");
    let first = type_of_name_after(&text, "Сообщить(Х)", "Сообщить(".len());
    let in_branch = type_of_name_after(&text, "А = Х;", "А = ".len());
    assert_eq!(in_branch, first);
}

/// `Х` is fixed to `Структура` by the check; `callee` declares the helpers the branch calls.
fn structure_source(callee: &str, branch: &str) -> String {
    format!(
        r#"
{callee}

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
{branch}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// What a cancelled narrowing leaves: the miss reported on the type the definition gave `Х`.
const MISS_ON_STALE_TYPE: &str = "НесуществующийМетод у ОбработкаОбъект.ТестоваяОбработка";
const COPY_FN: &str = "Функция Копия(Знач Параметр)\n    Возврат 1;\nКонецФункции";
const CHANGE_FN: &str = "Функция Изм(Параметр)\n    Возврат 1;\nКонецФункции";
const TAKE_TWO: &str = "Процедура Принять(А, Б)\nКонецПроцедуры";

/// The receiver of a call is evaluated before its arguments (measured in a live 8.3.27 server
/// context), so a by-value call in the arguments cannot have changed `Х` before `Х.Вставить`
/// looked it up: `Вставить` is a method `Структура` really has, and reporting it on the stale
/// receiver type is a false positive.
#[test]
fn a_call_in_the_arguments_does_not_cancel_the_narrowing_of_the_receiver() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&structure_source(COPY_FN, "        Х.Вставить(\"а\", Копия(Х));"));
    assert!(got.is_empty(), "`Вставить` exists on `Структура`: {got:?}");
}

/// The same shape with a method `Структура` lacks: the finding the narrowing owes.
#[test]
fn a_miss_on_the_receiver_survives_a_call_in_its_arguments() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&structure_source(COPY_FN, "        Х.НесуществующийМетод(Копия(Х));"));
    assert_eq!(got, vec![MISS_ON_CHECKED_TYPE.to_string()], "the receiver is read first");
}

/// Control: no order among the arguments of one call is measured, so a read in an argument
/// still treats a by-reference call in another argument as possibly writing first.
#[test]
fn a_by_reference_call_in_a_sibling_argument_still_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&structure_source(
        &format!("{CHANGE_FN}\n\n{TAKE_TWO}"),
        "        Принять(Х.НесуществующийМетод(), Изм(Х));",
    ));
    assert_eq!(
        got,
        vec![MISS_ON_STALE_TYPE.to_string()],
        "the sibling argument may have replaced `Х` first"
    );
}

/// A write inside the branch after the read reaches it only around the loop that encloses the
/// whole `Если`, and that loop tests the condition again: the fact stands.
#[test]
fn a_write_after_the_read_around_a_loop_enclosing_the_check_keeps_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&around_loop(&format!("{MISS}\n        Изменить(Х);")));
    assert_eq!(got, vec![MISS_ON_CHECKED_TYPE.to_string()], "the condition is tested again");
}

/// Control: the same write standing BEFORE the read reaches it with no test in between.
#[test]
fn a_write_before_the_read_around_a_loop_enclosing_the_check_still_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let got = unresolved(&around_loop(&format!("        Изменить(Х);\n{MISS}")));
    assert_eq!(
        got,
        vec![MISS_ON_STALE_TYPE.to_string()],
        "the callee may have replaced the checked value"
    );
}

fn around_loop(branch: &str) -> String {
    format!(
        r#"
Процедура Изменить(Параметр)
КонецПроцедуры

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Счетчик = 0;
    Пока Счетчик < 3 Цикл
        Счетчик = Счетчик + 1;
        Если ТипЗнч(Х) = Тип("Структура") Тогда
{branch}
        КонецЕсли;
    КонецЦикла;
КонецПроцедуры
"#
    )
}

/// A loop binding the name that encloses the read has rebound it on the way in.
#[test]
fn a_loop_binding_the_name_around_the_read_kills_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = "        Для Каждого Х Из Метаданные.Справочники Цикл\n            Х.НесуществующийМетод();\n        КонецЦикла;";
    let got = unresolved(&loop_source(branch, "        Сообщить(\"-\");"));
    assert!(got.is_empty(), "the loop variable replaced the checked value: {got:?}");
}

/// A loop binding the name that stands after the read cannot have run before it.
#[test]
fn a_loop_binding_the_name_after_the_read_does_not_kill_the_narrowing() {
    if !has_platform_data() {
        return;
    }
    let branch = format!("{MISS}\n{LOOP_OVER_X}");
    let got = unresolved(&loop_source(&branch, "        Сообщить(\"-\");"));
    assert_eq!(got, vec![MISS_ON_CHECKED_TYPE.to_string()], "the loop runs after the read");
}

/// `body` stands in the branch of a check that fixes `Х` to `Структура`.
fn assignment_in_branch(body: &str) -> String {
    format!(
        r#"
Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
{body}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

fn kind_of_ident_at(text: &str, ident: &str, marker: &str, shift: usize) -> hir::TypeKind {
    let (db, file_id) = setup(text);
    let start = text.find(marker).expect("marker is in the source") + shift;
    let node = db
        .parse(file_id)
        .syntax_node()
        .descendants()
        .find(|n| {
            n.kind() == syntax::SyntaxKind::EXPR
                && n.text() == ident
                && usize::from(n.text_range().start()) == start
        })
        .expect("the name is an expression at the marker");
    let id = hir::Semantics::new(&db).type_of_expr(file_id, &node);
    hir::Type::from_id(&db, file_id, id).kind().clone()
}

fn kind_of_name_at(text: &str, marker: &str, shift: usize) -> hir::TypeKind {
    kind_of_ident_at(text, "Х", marker, shift)
}

/// A read standing after an assignment of the same basic block sees the assigned type, not the
/// type the block was entered with.
#[test]
fn a_read_after_an_assignment_in_the_same_block_sees_the_assigned_type() {
    if !has_platform_data() {
        return;
    }
    let text = assignment_in_branch("        Х = 1;\n        А = Х;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Number(_)), "got {kind:?}");
}

/// Control: the same block without the assignment keeps the checked type, so the fixture does
/// reach the narrowing.
#[test]
fn a_read_in_a_block_without_an_assignment_sees_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = assignment_in_branch("        Б = 1;\n        А = Х;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// Control: a read standing before the assignment of the same block still has the block-entry
/// type.
#[test]
fn a_read_before_an_assignment_in_the_same_block_sees_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = assignment_in_branch("        А = Х;\n        Х = 1;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// The kind of the expression `name` that starts at `marker` plus `shift`.
fn kind_of_named_expr_at(text: &str, name: &str, marker: &str, shift: usize) -> hir::TypeKind {
    let (db, file_id) = setup(text);
    let start = text.find(marker).expect("marker is in the source") + shift;
    let node = db
        .parse(file_id)
        .syntax_node()
        .descendants()
        .find(|n| {
            n.kind() == syntax::SyntaxKind::EXPR
                && n.text() == name
                && usize::from(n.text_range().start()) == start
        })
        .expect("the name is an expression at the marker");
    let id = hir::Semantics::new(&db).type_of_expr(file_id, &node);
    hir::Type::from_id(&db, file_id, id).kind().clone()
}

/// An assignment to a name of the global context writes to a property of it, declares no local
/// and rebinds nothing, so a later read in the same block does not carry the assigned type.
#[test]
fn a_read_after_an_assignment_to_a_global_context_name_keeps_the_collection() {
    if !has_platform_data() {
        return;
    }
    let text =
        "\nПроцедура Тест() Экспорт\n    Документы = 1;\n    А = Документы;\nКонецПроцедуры\n";
    let kind = kind_of_named_expr_at(text, "Документы", "А = Документы;", "А = ".len());
    assert!(!matches!(kind, hir::TypeKind::Number(_)), "the assigned type leaked: {kind:?}");
}

/// `body` stands in the branch of a check that fixes `Х` to `Структура`; the module also holds a
/// procedure that takes its argument by reference and one that takes it by value.
fn call_in_branch(body: &str) -> String {
    format!(
        r#"
Процедура ПоСсылке(П)
    П = 1;
КонецПроцедуры

Процедура ПоЗначению(Знач П)
    П = 1;
КонецПроцедуры

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
{body}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// A call that may write the name back changes its value as surely as an assignment does, so a
/// read after it in the same block does not carry the checked type.
#[test]
fn a_read_after_a_by_reference_call_in_the_same_block_drops_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = call_in_branch("        ПоСсылке(Х);\n        А = Х;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(!matches!(kind, hir::TypeKind::Structure(_)), "the checked type survived: {kind:?}");
}

/// Control: a `Знач` parameter is not a write, so the checked type survives the same call shape.
#[test]
fn a_read_after_a_by_value_call_in_the_same_block_keeps_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = call_in_branch("        ПоЗначению(Х);\n        А = Х;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// Control: a by-reference call after the read cannot have changed what the read saw.
#[test]
fn a_read_before_a_by_reference_call_in_the_same_block_keeps_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = call_in_branch("        А = Х;\n        ПоСсылке(Х);");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// `body` stands in the branch of a check that fixes `Х` to `Структура`; the module also holds a
/// function that takes its argument by reference and one that takes it by value, so a call can
/// stand in a condition.
fn function_call_in_branch(body: &str) -> String {
    format!(
        r#"
Функция ПоСсылке(П)
    П = 1;
    Возврат Истина;
КонецФункции

Функция ПоЗначению(Знач П)
    П = 1;
    Возврат Истина;
КонецФункции

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
{body}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

/// A by-reference call in the condition of an `Если` writes before the branch runs, so a read in
/// that branch does not carry the checked type.
#[test]
fn a_read_after_a_by_reference_call_in_an_if_condition_drops_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = function_call_in_branch(
        "        Если ПоСсылке(Х) Тогда\n            А = Х;\n        КонецЕсли;",
    );
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(!matches!(kind, hir::TypeKind::Structure(_)), "the checked type survived: {kind:?}");
}

/// Control: a `Знач` parameter in the same condition is not a write.
#[test]
fn a_read_after_a_by_value_call_in_an_if_condition_keeps_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = function_call_in_branch(
        "        Если ПоЗначению(Х) Тогда\n            А = Х;\n        КонецЕсли;",
    );
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// The condition of an `ИначеЕсли` is a header point too: the call runs before its branch.
#[test]
fn a_read_after_a_by_reference_call_in_an_elsif_condition_drops_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = function_call_in_branch(
        "        Если Ложь Тогда\n        ИначеЕсли ПоСсылке(Х) Тогда\n            А = Х;\n        КонецЕсли;",
    );
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(!matches!(kind, hir::TypeKind::Structure(_)), "the checked type survived: {kind:?}");
}

/// Control: a `Знач` parameter in the same `ИначеЕсли` condition is not a write.
#[test]
fn a_read_after_a_by_value_call_in_an_elsif_condition_keeps_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = function_call_in_branch(
        "        Если Ложь Тогда\n        ИначеЕсли ПоЗначению(Х) Тогда\n            А = Х;\n        КонецЕсли;",
    );
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// A module that declares its own function under a name the platform owns: `own` is the
/// declaration, `check` the condition that reads like a guard, `body` stands in its branch.
fn own_function_guard(own: &str, check: &str, body: &str) -> String {
    format!(
        r#"
{own}

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если {check} Тогда
{body}
    КонецЕсли;
КонецПроцедуры
"#
    )
}

const OWN_TYPE_OF: &str =
    "Функция ТипЗнч(Знач Значение) Экспорт\n    Возврат Истина;\nКонецФункции";

/// A module's own `ТипЗнч` takes the name over from the platform, so `ТипЗнч(Х) = Тип("Структура")`
/// is a comparison of that function's result and fixes nothing about `Х`.
#[test]
fn a_module_function_named_like_the_type_of_function_proves_nothing_about_the_value() {
    if !has_platform_data() {
        return;
    }
    let text = own_function_guard(OWN_TYPE_OF, r#"ТипЗнч(Х) = Тип("Структура")"#, "        А = Х;");
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(!matches!(kind, hir::TypeKind::Structure(_)), "the module's call narrowed: {kind:?}");
}

/// Control: the same module without its own `ТипЗнч` narrows, so the fixture reaches the guard.
#[test]
fn the_same_module_without_its_own_type_of_function_narrows_the_value() {
    if !has_platform_data() {
        return;
    }
    let text = own_function_guard(
        "Процедура Другая()\nКонецПроцедуры",
        r#"ТипЗнч(Х) = Тип("Структура")"#,
        "        А = Х;",
    );
    let kind = kind_of_name_at(&text, "А = Х;", "А = ".len());
    assert!(matches!(kind, hir::TypeKind::Structure(_)), "got {kind:?}");
}

/// The inference path: a method looked up on the receiver of a check. With the platform's
/// `ТипЗнч` the branch is form data and the call is not reported; with the module's own function
/// there is no check and the object, which has no `Свойство`, is what the receiver is.
#[test]
fn a_module_function_named_like_the_type_of_function_does_not_silence_a_missing_method() {
    if !has_platform_data() {
        return;
    }
    let own = |own: &str| {
        own_function_guard(
            own,
            r#"ТипЗнч(Х) = Тип("ДанныеФормыСтруктура")"#,
            r#"        Х.Свойство("Организация", З);"#,
        )
    };
    let got = unresolved(&own(OWN_TYPE_OF));
    assert!(!got.is_empty(), "the module's call silenced the miss: {got:?}");
    let control = unresolved(&own("Процедура Другая()\nКонецПроцедуры"));
    assert!(control.is_empty(), "the platform's check must keep silencing it: {control:?}");
}

#[test]
fn elsif_header_writes_only_cancel_guards_evaluated_before_them() {
    if !has_platform_data() {
        return;
    }
    let write_before_elsif_guard = r#"
Функция Изменить(Значение)
    Значение = ЭтотОбъект;
    Возврат Ложь;
КонецФункции

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если Изменить(Х) Тогда
        Сообщить("1");
    ИначеЕсли ТипЗнч(Х) = Тип("ДанныеФормыСтруктура") Тогда
        Х.Свойство("Организация", З);
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(write_before_elsif_guard).is_empty(),
        "a write in an earlier condition happens before the ИначеЕсли check"
    );

    let write_between_negated_guard_and_else = r#"
Функция Изменить(Значение)
    Значение = ЭтотОбъект;
    Возврат Ложь;
КонецФункции

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) <> Тип("ДанныеФормыСтруктура") Тогда
        Сообщить("1");
    ИначеЕсли Изменить(Х) Тогда
        Сообщить("2");
    Иначе
        Х.Свойство("Организация", З);
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        !unresolved(write_between_negated_guard_and_else).is_empty(),
        "a write in an intermediate ИначеЕсли cancels the negated check before Иначе"
    );
}

#[test]
fn a_for_loop_in_a_sibling_nested_if_branch_does_not_cancel_the_outer_check() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Флаг) Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("ДанныеФормыСтруктура") Тогда
        Если Флаг Тогда
            Для Х = 1 По 2 Цикл
            КонецЦикла;
        Иначе
            Х.Свойство("Организация", З);
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "the loop in the sibling branch cannot reach the else branch without re-testing"
    );
}

#[test]
fn an_argumentless_call_cancels_narrowing_for_a_module_variable_receiver() {
    if !has_platform_data() {
        return;
    }
    let mutated = r#"
Перем Х;

Процедура Переписать()
    Х = ЭтотОбъект;
КонецПроцедуры

Процедура Тест() Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Переписать();
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(mutated).is_empty(),
        "an argumentless call can overwrite a module variable between check and use"
    );

    let untouched = r#"
Перем Х;

Процедура Тест() Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(untouched),
        vec!["НесуществующийМетод у Структура".to_string()],
        "without an intervening call the check still narrows the module variable"
    );
}

#[test]
fn a_later_sibling_by_val_call_does_not_cancel_the_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Функция Копия(Знач Значение)
    Возврат Значение;
КонецФункции

Процедура Принять(А, Б)
КонецПроцедуры

Процедура Тест() Экспорт
    Х = ЭтотОбъект;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Принять(Х.НесуществующийМетод(), Копия(Х));
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec!["НесуществующийМетод у Структура".to_string()],
        "by-val call in a later sibling argument cannot overwrite the receiver"
    );
}

#[test]
fn an_index_assignment_does_not_cancel_the_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Параметр) Экспорт
    Если ТипЗнч(Параметр) = Тип("Структура") Тогда
        Параметр["Ключ"] = 1;
        Параметр.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec!["НесуществующийМетод у Структура".to_string()],
        "indexed element write mutates the value in place rather than rebinding the variable"
    );
}

#[test]
fn a_by_ref_call_in_ternary_condition_cancels_ide_narrowing_in_arm() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Функция ПоСсылке(П)
    П = 1;
    Возврат Истина;
КонецФункции

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) <> Тип("Структура") Тогда
        Возврат;
    Иначе
        А = ?(ПоСсылке(Х), Х, 0);
    КонецЕсли;
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "), Х, 0", "), ".len());
    assert!(
        matches!(kind, hir::TypeKind::Unknown),
        "by-ref call in ternary condition must cancel IDE narrowing: {kind:?}"
    );
}

#[test]
fn english_query_result_type_check_preserves_query_projection() {
    if !has_platform_data() {
        return;
    }
    assert!(
        branch_result_is_projection(&query_result_under_check("QueryResult")),
        "English platform name must match the Russian QueryResult key and keep its columns"
    );
}

#[test]
fn a_dead_preprocessor_branch_does_not_restore_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("СправочникСсылка.Справочник1") Тогда
#Если Сервер И Не Сервер Тогда
        Х.НесуществующийМетод();
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "calls inside a dead preprocessor branch must not get checked-receiver diagnostics"
    );
}

#[test]
fn an_indexed_write_after_reassignment_does_not_restore_the_checked_type() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Х = Новый Массив(1);
        Х[0] = 1;
        Х.Добавить(2);
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "an indexed write after reassignment must not restore the earlier checked type: {:?}",
        unresolved(text)
    );
}

#[test]
fn a_shadowed_guard_call_in_ternary_cancels_narrowed_type_at() {
    let text = r#"
Функция ЗначениеЗаполнено(П)
    П = 1;
    Возврат Истина;
КонецФункции

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        А = ?(ЗначениеЗаполнено(Х), Х, 0);
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "), Х, 0", "), ".len()), hir::TypeKind::Unknown),
        "a shadowed guard call taking Х by reference must invalidate narrowed_type_at"
    );
}

#[test]
fn a_module_var_mutation_on_earlier_loop_iteration_cancels_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х;

Функция Сменить()
    Х = Новый Массив;
    Возврат 0;
КонецФункции

Процедура Тест() Экспорт
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Для Н = 1 По 2 Цикл
            А = ?(Н = 1, Сменить(), Х.ВГраница());
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "a module-variable mutation in an earlier loop iteration must cancel the checked receiver: {:?}",
        unresolved(text)
    );
}

#[test]
fn a_pure_type_builtin_does_not_cancel_checked_receiver_for_a_module_variable() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х;

Процедура Тест() Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Т = Тип("Число");
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "an unshadowed pure Тип built-in cannot mutate module state"
    );
}

#[test]
fn a_by_ref_call_in_a_dead_preprocessor_branch_does_not_cancel_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Изменить(П)
    П = 1;
КонецПроцедуры

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
#Если Сервер И Не Сервер Тогда
        Изменить(Х);
#КонецЕсли
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "writes inside an uncompiled preprocessor branch must not cancel live receiver narrowing"
    );
}

#[test]
fn a_not_type_check_before_a_loop_survives_inside_the_loop_body() {
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) <> Тип("Структура") Тогда
        Возврат;
    КонецЕсли;
    Для Н = 1 По 2 Цикл
        А = Х;
    КонецЦикла;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Structure(_)),
        "a type check proven before a loop must survive into the loop body when the loop does not overwrite Х"
    );
}

#[test]
fn a_module_variable_sharing_a_builtin_name_is_cancelled_by_an_argumentless_call() {
    if !has_platform_data() {
        return;
    }
    let untouched = r#"
Перем СтрДлина;

Процедура Тест() Экспорт
    Если ТипЗнч(СтрДлина) = Тип("Структура") Тогда
        СтрДлина.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(untouched),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "control: without a mutating call the type check fixes the module variable receiver"
    );

    let mutated = r#"
Перем СтрДлина;

Процедура Сменить()
    СтрДлина = Новый Массив;
КонецПроцедуры

Процедура Тест() Экспорт
    Если ТипЗнч(СтрДлина) = Тип("Структура") Тогда
        Сменить();
        А = СтрДлина.ВГраница();
        Б = СтрДлина;
    КонецЕсли;
КонецПроцедуры
"#;
    let got = unresolved(mutated);
    assert!(
        !got.iter().any(|msg| msg.contains("Структура")),
        "a module variable sharing a platform builtin name must drop the checked Структура type after a mutating call: {got:?}"
    );
    assert!(
        matches!(
            kind_of_ident_at(mutated, "СтрДлина", "Б = СтрДлина;", "Б = ".len()),
            hir::TypeKind::Unknown
        ),
        "CFG narrowing must also drop the checked type after the call"
    );
}

#[test]
fn a_dead_preprocessor_local_decl_does_not_shadow_a_module_variable() {
    let text = r#"
Перем Х;

Процедура Сменить()
    Х = Новый Массив;
КонецПроцедуры

Процедура Тест() Экспорт
#Если Сервер И Не Сервер Тогда
    Перем Х;
#КонецЕсли
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить();
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Unknown),
        "a Перем declaration inside a dead preprocessor branch must not shadow the live module variable"
    );
}

#[test]
fn a_call_in_an_unreachable_nested_elsif_does_not_cancel_outer_module_var_check() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х;

Функция Сменить()
    Х = 1;
    Возврат Истина;
КонецФункции

Процедура Тест(Флаг) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Если Флаг Тогда
            Х.НесуществующийМетод();
        ИначеЕсли Сменить() Тогда
            А = 1;
        КонецЕсли;
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "a call in a later nested ИначеЕсли condition cannot reach the earlier Тогда branch"
    );
}

#[test]
fn sibling_roots_of_an_assignment_invalidate_each_other() {
    let text = r#"
Функция Левый(П)
    П = "л";
    Возврат 0;
КонецФункции

Функция Правый(П)
    П = "п";
    Возврат 1;
КонецФункции

Процедура Тест(Х) Экспорт
    М = Новый Массив(1);
    Если ТипЗнч(Х) <> Тип("Структура") Тогда
        Возврат;
    КонецЕсли;
    М[Левый(Х)] = Правый(Х);
КонецПроцедуры
"#;
    let left = kind_of_name_at(text, "Левый(Х)", "Левый(".len());
    let right = kind_of_name_at(text, "Правый(Х)", "Правый(".len());
    assert!(
        !matches!((&left, &right), (hir::TypeKind::Structure(_), hir::TypeKind::Structure(_))),
        "sibling roots of an assignment with by-ref calls cannot both keep the prior narrowing: left={left:?}, right={right:?}"
    );
}

#[test]
fn unused_module_variables_do_not_inflate_rebound_calls() {
    use hir::{DefDatabase, DefWithBodyId, HirDatabase, ModuleId};

    let mut decls = String::new();
    for i in 0..128 {
        decls.push_str(&format!("Перем Поле{i};\n"));
    }
    let calls = "Пинг();\n".repeat(64);
    let text = format!(
        "{decls}Процедура Пинг()\nКонецПроцедуры\nПроцедура Тест() Экспорт\n{calls}КонецПроцедуры\n"
    );
    let (db, file_id) = setup(&text);
    let bodies = db.module_bodies(ModuleId::new(file_id));
    let (key, _) =
        bodies.iter_bodies().find(|(_, b)| b.stmts_iter().count() == 64).expect("Тест body");
    let solution = db.narrow(file_id, DefWithBodyId::Method(key)).expect("narrow solution");
    assert_eq!(
        solution.recorded_rebound_calls(),
        0,
        "module variables not referenced in the method must not populate rebound_calls"
    );
}

#[test]
fn a_dead_preprocessor_branch_is_excluded_from_cfg_join() {
    let text = r#"
Процедура Тест() Экспорт
    Х = Неопределено;
#Если Сервер И Не Сервер Тогда
    Х = 1;
#Иначе
    Х = 1;
#КонецЕсли
    А = Х;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Number(_)),
        "a dead preprocessor branch must not leak the pre-branch type into the join after #КонецЕсли"
    );
}

#[test]
fn a_this_object_write_cancels_narrowing_of_an_exported_module_variable() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

Процедура Тест() Экспорт
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        ЭтотОбъект.Х = Новый Массив;
        А = Х.ВГраница();
        Б = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        Vec::<String>::new(),
        "writing ЭтотОбъект.Х must cancel the checked Структура type on Х"
    );
    assert!(
        !matches!(kind_of_name_at(text, "Б = Х;", "Б = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must also drop Структура after ЭтотОбъект.Х = ..."
    );
}

#[test]
fn a_confirming_type_check_preserves_structure_fields() {
    let text = r#"
Процедура Тест() Экспорт
    Х = Новый Структура("Ключ", 1);
    До = Х;
    Если ТипЗнч(Х) <> Тип("Структура") Тогда
        Возврат;
    КонецЕсли;
    После = Х;
КонецПроцедуры
"#;
    for marker in ["До = ", "После = "] {
        assert!(
            matches!(
                kind_of_name_at(text, &format!("{marker}Х;"), marker.len()),
                hir::TypeKind::Structure(f) if f.fields.is_some()
            ),
            "confirming ТипЗнч(Х) <> Тип(\"Структура\") must keep structure fields at {marker}"
        );
    }
}

#[test]
fn a_by_ref_call_in_right_operand_of_comparison_does_not_cancel_left_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Функция Изм(П)
    П = 1;
    Возврат 0;
КонецФункции

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        А = Х.НесуществующийМетод() = Изм(Х);
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "a call in the right operand of `=` runs after the receiver in the left operand"
    );
}

#[test]
fn a_module_variable_with_greek_final_sigma_is_invalidated_on_call() {
    let text = r#"
Перем ΟΣ;

Процедура Сменить()
    ΟΣ = Новый Массив;
КонецПроцедуры

Процедура Тест() Экспорт
    Если ТипЗнч(ΟΣ) = Тип("Структура") Тогда
        Сменить();
        А = ΟΣ;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_ident_at(text, "ΟΣ", "А = ΟΣ;", "А = ".len()), hir::TypeKind::Unknown),
        "module-variable invalidation must match fold_lower normalization for Greek final sigma"
    );
}

#[test]
fn a_for_loop_header_propagates_body_mutations_to_exception_handler() {
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) <> Тип("Число") Тогда
        Возврат;
    КонецЕсли;
    Попытка
        Для Сч = 1 По 2 Цикл
            Х = Неопределено;
            Сч = Неопределено;
        КонецЦикла;
    Исключение
        А = Х;
    КонецПопытки;
КонецПроцедуры
"#;
    assert!(
        !matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Number(_)),
        "an exception on loop-header re-entry must carry body mutations into Исключение"
    );
}

#[test]
fn a_self_alias_field_write_cancels_narrowing_of_an_exported_module_variable() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

Процедура Тест() Экспорт
    О = ЭтотОбъект;
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        О.Х = Новый Массив;
        А = Х.ВГраница();
        Б = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        Vec::<String>::new(),
        "writing through an alias of ЭтотОбъект must cancel the checked Структура type on Х"
    );
    assert!(
        !matches!(kind_of_name_at(text, "Б = Х;", "Б = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must drop Структура after writing Х through an alias of ЭтотОбъект"
    );
}

#[test]
fn a_shadowed_this_form_parameter_write_does_not_cancel_module_variable_narrowing() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

Процедура Тест(Знач ЭтаФорма) Экспорт
    ЭтаФорма = Новый Структура("Х", 0);
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        ЭтаФорма.Х = 1;
        А = Х;
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "writing a shadowed ЭтаФорма parameter must not cancel checked-receiver narrowing on Х"
    );
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Structure(_)),
        "writing a shadowed ЭтаФорма parameter must not drop CFG narrowing on Х"
    );
}

#[test]
fn a_for_each_loop_that_always_returns_keeps_pre_loop_narrowing_after_loop() {
    let text = r#"
Процедура Тест(Х, М) Экспорт
    Если ТипЗнч(Х) <> Тип("Структура") Тогда
        Возврат;
    КонецЕсли;
    Для Каждого Х Из М Цикл
        Возврат;
    КонецЦикла;
    А = Х;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Structure(_)),
        "code after a Для Каждого loop that always returns runs only when the collection is empty"
    );
}

#[test]
fn an_empty_dead_preprocessor_branch_is_excluded_from_cfg_join() {
    let text = r#"
Процедура Тест() Экспорт
    Х = Неопределено;
#Если Сервер И Не Сервер Тогда
#Иначе
    Х = 1;
#КонецЕсли
    А = Х;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Number(_)),
        "an empty dead preprocessor branch must not leak the pre-branch type into the join"
    );
}

#[test]
fn a_this_object_write_invalidates_a_module_variable_with_greek_final_sigma() {
    let text = r#"
Перем ΟΣ Экспорт;

Процедура Тест() Экспорт
    Если ТипЗнч(ΟΣ) = Тип("Структура") Тогда
        ЭтотОбъект.ΟΣ = Новый Массив;
        А = ΟΣ;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_ident_at(text, "ΟΣ", "А = ΟΣ;", "А = ".len()), hir::TypeKind::Unknown),
        "writing ЭтотОбъект.ΟΣ must invalidate module variable ΟΣ with Greek final sigma"
    );
}

#[test]
fn a_one_sided_overwrite_does_not_restore_the_base_parameter_type() {
    let text = "// Параметры:\n\
                //   Х - Неопределено, Структура:\n\
                //    * Адрес - Строка - адрес.\n\
                Процедура Тест(Х, Флаг) Экспорт\n\
                \tЕсли Флаг Тогда\n\
                \t\tХ = 1;\n\
                \tКонецЕсли;\n\
                \tЕсли Х <> Неопределено Тогда\n\
                \t\tА = Х;\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Union(_)),
        "a one-sided overwrite must not collapse back to the documented base type: got {kind:?}"
    );
}

#[test]
fn a_compound_self_receiver_write_cancels_narrowing_of_an_exported_module_variable() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

Процедура Тест() Экспорт
    Контейнер = Новый Структура("Владелец", ЭтотОбъект);
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Контейнер.Владелец.Х = Новый Массив;
        А = Х.ВГраница();
        Б = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        Vec::<String>::new(),
        "writing an exported module variable through a compound receiver holding ЭтотОбъект must cancel checked-receiver narrowing"
    );
    assert!(
        !matches!(kind_of_name_at(text, "Б = Х;", "Б = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must also drop Структура after a compound self-receiver write"
    );
}

#[test]
fn a_local_declaration_in_another_preprocessor_branch_does_not_shadow_a_module_variable() {
    let text = r#"
Перем Х;

Процедура Сменить()
    Х = Новый Массив;
КонецПроцедуры

Процедура Тест() Экспорт
#Если ВнешнееСоединение Тогда
    Перем Х;
#Иначе
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить();
        А = Х;
    КонецЕсли;
#КонецЕсли
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Unknown),
        "a local Перем in an incompatible preprocessor branch must not suppress module-variable invalidation"
    );
}

#[test]
fn an_unreachable_preprocessor_function_does_not_shadow_builtin_type_of() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
#Если Сервер И Не Сервер Тогда
Функция ТипЗнч(Знач П)
    Возврат Тип("Число");
КонецФункции
#КонецЕсли

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "an unreachable preprocessor-contradiction function must not shadow platform ТипЗнч"
    );
}

#[test]
fn non_raising_assignments_at_try_start_survive_into_the_exception_handler() {
    let text = r#"
Процедура Тест() Экспорт
    Х = Неопределено;
    Попытка
        Х = 1;
        Р = 1 / 0;
    Исключение
        А = Х;
    КонецПопытки;
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Number(_)),
        "non-raising assignments before the first potentially failing statement must hold in Исключение: got {kind:?}"
    );
}

#[test]
fn server_and_not_server_preprocessor_blocks_do_not_mix_in_one_compilation() {
    let text = r#"
Процедура Тест() Экспорт
    Х = 1;
#Если Сервер Тогда
    Х = Неопределено;
#КонецЕсли
#Если Не Сервер Тогда
    А = Х;
#КонецЕсли
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Number(_)),
        "Сервер and Не Сервер blocks cannot both compile in the same compilation unit: got {kind:?}"
    );
}

#[test]
fn a_later_self_alias_assignment_does_not_retroactively_cancel_an_earlier_field_write() {
    let text = r#"
Перем Х Экспорт;

Процедура Тест() Экспорт
    О = Новый Структура("Х", 0);
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        О.Х = 1;
        А = Х;
        О = ЭтотОбъект;
    КонецЕсли;
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Structure(_)),
        "a later assignment of ЭтотОбъект to О must not cancel narrowing after an earlier Structure field write: got {kind:?}"
    );
}

#[test]
fn greek_sigma_casing_variants_match_between_guard_and_assignment() {
    if !has_platform_data() {
        return;
    }
    let text = "Процедура Тест(ΟΣ) Экспорт\n\
                \tЕсли ТипЗнч(ΟΣ) = Тип(\"Структура\") Тогда\n\
                \t\tοσ = Новый Массив;\n\
                \t\tА = ΟΣ.ВГраница();\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    assert_eq!(
        unresolved(text),
        Vec::<String>::new(),
        "assignment via οσ (U+03C3) must invalidate checked receiver ΟΣ (U+03A3)"
    );
}

#[test]
fn a_returning_branch_assignment_does_not_mask_a_self_alias_write() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

Процедура Тест(Флаг) Экспорт
    О = ЭтотОбъект;
    Если Флаг Тогда
        О = Новый Структура("Х", 0);
        Возврат;
    КонецЕсли;
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        О.Х = Новый Массив;
        А = Х;
        Б = Х.ВГраница();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        Vec::<String>::new(),
        "О holds ЭтотОбъект on the fallthrough path so О.Х = Новый Массив must cancel checked-receiver narrowing"
    );
    assert!(
        !matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must also drop Структура after О.Х = Новый Массив"
    );
}

#[test]
fn mutually_exclusive_server_and_not_server_blocks_do_not_cancel_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Сменить(П)
    П = 1;
КонецПроцедуры

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
#Если Не Сервер Тогда
        Сменить(Х);
#КонецЕсли
#Если Сервер Тогда
        Х.НесуществующийМетод();
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "a by-ref write in #Если Не Сервер must not cancel a checked receiver in #Если Сервер"
    );
}

#[test]
fn an_enclosing_module_server_directive_excludes_an_inner_not_server_block() {
    let text = r#"
#Если Сервер Тогда
Процедура Тест() Экспорт
    Х = 1;
#Если Не Сервер Тогда
    Х = Неопределено;
#КонецЕсли
    А = Х;
КонецПроцедуры
#КонецЕсли
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Number(_)),
        "inner #Если Не Сервер inside #Если Сервер method cannot compile: got {kind:?}"
    );
}

#[test]
fn a_conditional_local_declaration_preserves_narrowing_after_a_call_in_the_same_block() {
    let text = r#"
Перем Х;

Процедура Сменить()
    Х = 1;
КонецПроцедуры

Процедура Тест(П) Экспорт
#Если Сервер Тогда
    Перем Х;
    Х = П;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить();
        А = Х;
    КонецЕсли;
#КонецЕсли
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Structure(_)),
        "a conditional local Перем Х active in #Если Сервер must keep its narrowing across an argumentless call in the same block: got {kind:?}"
    );
}

#[test]
fn a_module_variable_under_a_contradiction_directive_does_not_cancel_local_narrowing() {
    let text = r#"
#Если Сервер И Не Сервер Тогда
Перем Х;
#КонецЕсли

Процедура Действие()
    Возврат;
КонецПроцедуры

Процедура Тест(П) Экспорт
    Х = П;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Действие();
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Structure(_)),
        "an unreachable module Перем under #Если Сервер И Не Сервер must not treat local Х as module state: got {kind:?}"
    );
}

#[test]
fn a_by_ref_call_on_final_sigma_parameter_does_not_invalidate_distinct_sigma_parameter() {
    let text = "Процедура Сменить(П)\n\
                \tП = 1;\n\
                КонецПроцедуры\n\
                Процедура Тест(ΟΣ, ος) Экспорт\n\
                \tЕсли ТипЗнч(ΟΣ) = Тип(\"Структура\") Тогда\n\
                \t\tСменить(ος);\n\
                \t\tА = ΟΣ;\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    let kind = kind_of_ident_at(text, "ΟΣ", "А = ΟΣ;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Structure(_)),
        "passing distinct parameter ος (U+03C2) by reference must not invalidate ΟΣ (U+03A3): got {kind:?}"
    );
}

#[test]
fn copying_this_object_into_a_module_variable_preserves_type_in_later_branch() {
    let text = r#"
Перем Х;

Процедура Тест(Флаг) Экспорт
    Х = ЭтотОбъект;
    Если Флаг Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::ThisObject { .. }),
        "copying unmodified ЭтотОбъект into a module variable must keep ThisObject across blocks: got {kind:?}"
    );
}

#[test]
fn rechecking_structure_after_a_by_ref_call_does_not_restore_stale_documented_fields() {
    let text = "Процедура Сменить(П)\n\
                \tП = Новый Структура;\n\
                КонецПроцедуры\n\n\
                // Параметры:\n\
                //   Х - Структура:\n\
                //    * Адрес - Строка - адрес.\n\
                Процедура Тест(Х) Экспорт\n\
                \tСменить(Х);\n\
                \tЕсли ТипЗнч(Х) = Тип(\"Структура\") Тогда\n\
                \t\tА = Х;\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Structure(ref f) if f.fields.is_none()),
        "re-checking ТипЗнч(Х) = Тип(\"Структура\") after a by-ref call must not restore stale documented fields: got {kind:?}"
    );
}

#[test]
fn nested_mutually_exclusive_server_directives_suppress_checked_receiver_diagnostics() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
#Если Сервер Тогда
#Если Не Сервер Тогда
        Х.НесуществующийМетод();
#КонецЕсли
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "nested #Если Не Сервер inside #Если Сервер is unreachable in every compilation mode: {:?}",
        unresolved(text)
    );
}

#[test]
fn server_mode_selects_the_matching_local_overload_for_by_ref_invalidation() {
    let text = r#"
#Если Сервер Тогда
Процедура Сменить(Знач П)
КонецПроцедуры
#Иначе
Процедура Сменить(П)
    П = Новый Массив;
КонецПроцедуры
#КонецЕсли

Процедура Тест(Х) Экспорт
#Если Не Сервер Тогда
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить(Х);
        А = Х;
    КонецЕсли;
#КонецЕсли
КонецПроцедуры
"#;
    let kind = kind_of_name_at(text, "А = Х;", "А = ".len());
    assert!(
        matches!(kind, hir::TypeKind::Unknown),
        "under #Если Не Сервер, Сменить(Х) resolves to the by-ref overload and must cancel Структура: got {kind:?}"
    );
}

#[test]
fn a_conditional_local_declaration_in_a_subset_of_envs_does_not_shield_module_var_after_endif() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х;

Процедура Сменить()
    Х = Новый Массив;
КонецПроцедуры

Процедура Тест() Экспорт
#Если ВнешнееСоединение Тогда
    Перем Х;
    Возврат;
#КонецЕсли
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить();
        А = Х.ВГраница();
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "a conditional Перем Х only in ВнешнееСоединение must not shield module variable Х outside #Если: {:?}",
        unresolved(text)
    );
}

#[test]
fn a_dead_by_val_declaration_does_not_mask_a_live_by_ref_overload_on_loop_back_edge() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
#Если Сервер И Не Сервер Тогда
Процедура Сменить(Знач П)
КонецПроцедуры
#КонецЕсли

Процедура Сменить(П)
    П = Новый Массив;
КонецПроцедуры

Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Для Н = 1 По 2 Цикл
            Если Н = 2 Тогда
                А = Х.ВГраница();
            КонецЕсли;
            Сменить(Х);
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "an unreachable Знач declaration must not mask the live by-ref overload on a loop back-edge: {:?}",
        unresolved(text)
    );
}

#[test]
fn a_by_ref_call_on_final_sigma_parameter_does_not_cancel_checked_receiver_on_distinct_sigma() {
    if !has_platform_data() {
        return;
    }
    let text = "Процедура Сменить(П)\n\
                \tП = 1;\n\
                КонецПроцедуры\n\
                Процедура Тест(ΟΣ, ος) Экспорт\n\
                \tЕсли ТипЗнч(ΟΣ) = Тип(\"Структура\") Тогда\n\
                \t\tСменить(ος);\n\
                \t\tΟΣ.НесуществующийМетод();\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "passing distinct parameter ος (U+03C2) by reference must not cancel checked receiver ΟΣ (U+03A3)"
    );
}

#[test]
fn a_shared_call_with_both_by_val_and_by_ref_preproc_overloads_cancels_narrowing() {
    let text = r#"
#Если Сервер Тогда
Процедура Сменить(Знач П)
КонецПроцедуры
#Иначе
Процедура Сменить(П)
    П = Новый Массив;
КонецПроцедуры
#КонецЕсли
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Сменить(Х);
#Если Не Сервер Тогда
        А = Х;
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Unknown),
        "when both Знач and by-ref #Если overloads are reachable at the call site, narrowing must be dropped"
    );
}

#[test]
fn reassigning_documented_structure_parameter_to_empty_new_structure_does_not_leak_param_fields() {
    let text = r#"
// Параметры:
//   Х - Структура:
//    * Адрес - Строка - адрес.
Процедура Тест(Х) Экспорт
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(
            kind_of_name_at(text, "А = Х;", "А = ".len()),
            hir::TypeKind::Structure(f) if f.fields.is_none()
        ),
        "fresh Новый Структура must not inherit fields from the parameter's documentation"
    );
}

#[test]
fn unreachable_else_inside_same_server_preproc_branch_does_not_diagnose_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
#Если Сервер Тогда
#Если Сервер Тогда
        А = 1;
#Иначе
        Х.НесуществующийМетод();
#КонецЕсли
#КонецЕсли
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "nested #Иначе after #Если Сервер inside #Если Сервер is unreachable in every consistent mode: {:?}",
        unresolved(text)
    );
}

#[test]
fn write_inside_impossible_nested_server_mode_does_not_cancel_live_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Сменить(П)
    П = 1;
КонецПроцедуры
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
#Если Сервер Тогда
#Если Не Сервер Тогда
        Сменить(Х);
#КонецЕсли
#КонецЕсли
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
"#;
    assert_eq!(
        unresolved(text),
        vec![MISS_ON_CHECKED_TYPE.to_string()],
        "a call inside #Если Сервер / #Если Не Сервер cannot run and must not cancel live narrowing"
    );
}

#[test]
fn confirming_structure_type_check_preserves_keys_added_by_insert() {
    let text = r#"
Процедура Тест() Экспорт
    Х = Новый Структура("Ключ", 1);
    Х.Вставить("Ключ", "текст");
    Х.Вставить("Имя", "А");
    Б = Х;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    for marker in ["Б = Х;", "А = Х;"] {
        let hir::TypeKind::Structure(f) = kind_of_name_at(text, marker, "А = ".len()) else {
            panic!("expected Structure at {marker}");
        };
        assert_eq!(
            f.fields.expect("expected structure fields").fields.len(),
            2,
            "confirming ТипЗнч must keep both keys collected by structure_keys at {marker}"
        );
    }
}

#[test]
fn shared_call_still_reports_arity_mismatch_when_server_overload_requires_an_argument() {
    use hir::HirDatabase;

    let (db, id) = setup(
        "#Если Сервер Тогда\n\
         Процедура Принять(П)\n\
         КонецПроцедуры\n\
         #Иначе\n\
         Процедура Принять()\n\
         КонецПроцедуры\n\
         #КонецЕсли\n\
         Процедура Тест() Экспорт\n\
         \tПринять();\n\
         КонецПроцедуры\n",
    );
    assert!(
        db.arg_diagnostics(id).iter().any(|(_, d)| matches!(
            d,
            hir::InferenceDiagnostic::MismatchedArgCount { required_count: 1, found: 0, .. }
        )),
        "unconditional Принять() must still report MismatchedArgCount against the server declaration"
    );
}

#[test]
fn local_callee_accessibility_unions_all_reachable_preproc_declarations() {
    use hir::HirDatabase;

    let (db, id) = setup(
        "#Если Сервер И Не Сервер Тогда\n\
         Процедура Пинг()\n\
         КонецПроцедуры\n\
         #ИначеЕсли ВнешнееСоединение Тогда\n\
         Процедура Пинг()\n\
         КонецПроцедуры\n\
         #Иначе\n\
         Процедура Пинг()\n\
         КонецПроцедуры\n\
         #КонецЕсли\n\
         Процедура Тест() Экспорт\n\
         \tПинг();\n\
         КонецПроцедуры\n",
    );
    assert!(
        !db.infer(id)
            .diagnostics
            .iter()
            .any(|(_, d)| matches!(d, hir::InferenceDiagnostic::ModuleAccessibility { .. })),
        "combined #ИначеЕсли ВнешнееСоединение + #Иначе declarations cover all environments"
    );
}

#[test]
fn method_inside_contradictory_nested_server_preproc_does_not_diagnose_checked_receiver() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
#Если Сервер Тогда
#Если Не Сервер Тогда
Процедура Тест(Х) Экспорт
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Х.НесуществующийМетод();
    КонецЕсли;
КонецПроцедуры
#КонецЕсли
#КонецЕсли
"#;
    assert!(
        unresolved(text).is_empty(),
        "a method wrapped in #Если Сервер / #Если Не Сервер is unreachable in every mode: {:?}",
        unresolved(text)
    );
}

#[test]
fn distinct_final_sigma_assignment_does_not_hide_prior_reassignment_of_target_sigma() {
    if !has_platform_data() {
        return;
    }
    let text = "Процедура Тест(ΟΣ, ος) Экспорт\n\
                \tЕсли ТипЗнч(ΟΣ) = Тип(\"Структура\") Тогда\n\
                \t\tΟΣ = Новый Массив;\n\
                \t\tος = 1;\n\
                \t\tА = ΟΣ.ВГраница();\n\
                \tКонецЕсли;\n\
                КонецПроцедуры\n";
    assert!(
        unresolved(text).is_empty(),
        "ος = 1 colliding under fold_lower must not hide earlier ΟΣ = Новый Массив: {:?}",
        unresolved(text)
    );
}

#[test]
fn indexed_write_through_this_object_cancels_checked_export_module_variable() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;
Процедура Тест() Экспорт
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        ЭтотОбъект["Х"] = Новый Массив;
        А = Х.ВГраница();
        Б = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "writing ЭтотОбъект[\"Х\"] must cancel checked Структура receiver on Х: {:?}",
        unresolved(text)
    );
    assert!(
        !matches!(kind_of_name_at(text, "Б = Х;", "Б = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must also drop Структура after ЭтотОбъект[\"Х\"] = ..."
    );
}

#[test]
fn confirming_structure_check_preserves_literal_fields_even_after_earlier_scalar_type() {
    let text = r#"
Процедура Тест() Экспорт
    Х = 1;
    В = Х;
    Х = Новый Структура("Ключ", 1);
    Б = Х;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    for marker in ["Б = Х;", "А = Х;"] {
        assert!(
            matches!(
                kind_of_name_at(text, marker, "А = ".len()),
                hir::TypeKind::Structure(f) if f.fields.is_some()
            ),
            "literal structure fields must remain visible at {marker}"
        );
    }
}

#[test]
fn confirming_structure_check_keeps_structure_type_past_returning_branch_overwrite() {
    let text = r#"
Процедура Тест(Флаг) Экспорт
    Х = Новый Структура("Ключ", 1);
    Б = Х;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Если Флаг Тогда
            Х = 1;
            Возврат;
        КонецЕсли;
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        matches!(kind_of_name_at(text, "А = Х;", "А = ".len()), hir::TypeKind::Structure(_)),
        "returning branch Х = 1 must not override proven Structure type on remaining path"
    );
}

#[test]
fn write_through_documented_catalog_object_parameter_cancels_export_module_var_narrowing() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Перем Х Экспорт;

// Параметры:
//   Объект - СправочникОбъект - редактируемый объект.
Процедура Тест(Объект) Экспорт
    Х = Новый Структура;
    Если ТипЗнч(Х) = Тип("Структура") Тогда
        Объект.Х = Новый Массив;
        А = Х.ВГраница();
        Б = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    assert!(
        unresolved(text).is_empty(),
        "writing Объект.Х through a СправочникОбъект parameter may mutate export Перем Х: {:?}",
        unresolved(text)
    );
    assert!(
        !matches!(kind_of_name_at(text, "Б = Х;", "Б = ".len()), hir::TypeKind::Structure(_)),
        "CFG narrowing must also drop Структура after Объект.Х = ... on СправочникОбъект"
    );
}

#[test]
fn confirming_query_type_check_preserves_query_text_projection() {
    if !has_platform_data() {
        return;
    }
    let text = r#"
Процедура Тест() Экспорт
    Х = Новый Запрос;
    Х.Текст = "ВЫБРАТЬ 1 КАК Поле";
    Б = Х;
    Если ТипЗнч(Х) = Тип("Запрос") Тогда
        А = Х;
    КонецЕсли;
КонецПроцедуры
"#;
    for marker in ["Б = Х;", "А = Х;"] {
        assert!(
            matches!(
                kind_of_name_at(text, marker, "А = ".len()),
                hir::TypeKind::Query { projections } if projections.iter().any(Option::is_some)
            ),
            "confirming ТипЗнч(Х) = Тип(\"Запрос\") must keep query projection at {marker}"
        );
    }
}

#[test]
fn query_text_dataflow_handles_greek_final_sigma_variable_name() {
    let text = "Процедура Тест()\n\
                \tΟΣ = Новый Запрос;\n\
                \tΟΣ.Текст = \"ВЫБРАТЬ 1 КАК Поле\";\n\
                \tΟΣ.Выполнить();\n\
                КонецПроцедуры\n";
    let (db, id) = setup(text);
    let iface = hir::DefDatabase::module_interface(&db, hir::ModuleId::new(id));
    let method = iface.methods().find(|m| m.name.as_str() == "Тест").expect("method Тест");
    assert_eq!(
        hir::executed_query_texts(&db, method.id).len(),
        1,
        "reaching_defs per-char folding must stay aligned with query_text_dataflow for ΟΣ"
    );
}

#[test]
fn live_mobile_else_branch_is_not_killed_by_dead_stmts_in_narrowing() {
    let src = "Процедура Тест() Экспорт\n\
               \tХ = Неопределено;\n\
               \t#Если Не МобильноеПриложениеСервер Тогда\n\
               \tХ = 1;\n\
               \t#Иначе\n\
               \tФлаг = Истина;\n\
               \t#КонецЕсли\n\
               \tА = Х;\n\
               КонецПроцедуры\n";
    let k = kind_of_name_at(src, "А = Х;", "А = ".len());
    assert!(
        matches!(k, hir::TypeKind::Union(_)),
        "mobile #Иначе branch keeps Х as Неопределено so join must stay Union, got {k:?}"
    );
}
