//! `ТипЗнч(Х) = Тип("Т")` fixes the type of `Х` inside its branch, whatever `Т` is.
//!
//! A type name that cannot be lowered is a gap in resolution, and a gap must never surface as a
//! stale type: the type `Х` carried before the check stays out of a branch whose own condition
//! rules it out. These tests pin that for the method-call diagnostic, next to a control that
//! keeps a genuine miss on a resolvable type reportable.

use hir::{HirDatabase, InferenceDiagnostic};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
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
