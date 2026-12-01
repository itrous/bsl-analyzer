//! A platform object built by a constructor that takes arguments is as definite a receiver as
//! one built without them, so a member the attested surface lacks is reported on both. The
//! verdict still rests on the attestation: a type whose surface no overlay attests stays
//! silent whatever its constructor, and a receiver that holds another value on another path
//! stays silent too.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::{RootDatabaseImpl, SalsaProvider};
use ide_diagnostics::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use test_fixture::Fixture;

#[test]
#[cfg_attr(
    corpus_contract,
    ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
)]
fn a_missing_method_of_a_constructor_with_arguments_is_reported() {
    let source = "Процедура Тест()
    Цвет = Новый Цвет(1, 2, 3);
    Цвет.НетТакогоМетода();
КонецПроцедуры";
    assert_eq!(
        messages_of(source, DiagnosticCode::UnresolvedMethodCall),
        ["Метод 'НетТакогоМетода' не найден у 'Цвет'"]
    );
}

#[test]
#[cfg_attr(
    corpus_contract,
    ignore = "the corpus profile serves a versionless corpus: the completeness gate is shut by contract"
)]
fn a_missing_field_of_a_constructor_with_arguments_is_reported() {
    let source = "Процедура Тест()
    Описание = Новый ОписаниеТипов(\"Строка\");
    Значение = Описание.НетТакогоСвойства;
КонецПроцедуры";
    let messages = messages_of(source, DiagnosticCode::UnresolvedField);
    assert_eq!(messages.len(), 1, "expected one UnresolvedField, got: {messages:?}");
    assert!(messages[0].contains("НетТакогоСвойства"), "{messages:?}");
}

/// The members these types do have never report, whichever surface they belong to.
#[test]
fn members_the_constructed_objects_have_stay_silent() {
    let source = "Процедура Тест()
    Описание = Новый ОписаниеТипов(\"Число\");
    Содержит = Описание.СодержитТип(Тип(\"Число\"));
    Квалификаторы = Описание.КвалификаторыЧисла;
    Разрядность = Квалификаторы.Разрядность;
    Цвет = Новый Цвет(10, 20, 30);
    Красный = Цвет.Красный;
    Абсолютный = Цвет.ПолучитьАбсолютный();
    Строковые = Новый КвалификаторыСтроки(10);
    Длина = Строковые.Длина;
    Хранилище = Новый ХранилищеЗначения(\"тест\");
    Значение = Хранилище.Получить();
КонецПроцедуры";
    assert!(member_findings(source).is_empty(), "{:?}", member_findings(source));
}

/// The verdict rests on the attestation, not on the construction: no overlay attests the
/// surface of `ЗаписьДанных`, so a member it lacks stays silent although the receiver is as
/// definite as the ones above.
#[test]
fn a_type_whose_surface_is_not_attested_stays_silent() {
    let source = "Процедура Тест()
    Запись = Новый ЗаписьДанных(\"c:\\\\файл\");
    Запись.НетТакогоМетода();
    Значение = Запись.НетТакогоСвойства;
КонецПроцедуры";
    assert!(member_findings(source).is_empty(), "{:?}", member_findings(source));
}

/// A receiver that holds a structure on one path and the constructed object on another may
/// well own the member, so the miss has to hold on every path — the constructor's arguments
/// do not change that.
#[test]
fn a_receiver_holding_another_value_on_another_path_stays_silent() {
    let source = "Процедура Тест(Условие)
    Приёмник = Новый Структура(\"ТолькоВСтруктуре\", 1);
    Если Условие Тогда
        Приёмник = Новый Цвет(1, 2, 3);
    КонецЕсли;
    Значение = Приёмник.ТолькоВСтруктуре;
КонецПроцедуры";
    assert!(member_findings(source).is_empty(), "{:?}", member_findings(source));
}

fn member_findings(source: &str) -> Vec<String> {
    run_diagnostics(source)
        .into_iter()
        .filter(|d| {
            d.code == DiagnosticCode::UnresolvedMethodCall
                || d.code == DiagnosticCode::UnresolvedField
        })
        .map(|d| format!("{}: {}", d.code.as_str(), d.message))
        .collect()
}

fn messages_of(source: &str, code: DiagnosticCode) -> Vec<String> {
    run_diagnostics(source).into_iter().filter(|d| d.code == code).map(|d| d.message).collect()
}

fn run_diagnostics(source: &str) -> Vec<Diagnostic> {
    let fixture = Fixture::parse(&format!("//- /test.bsl\n{source}"));
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();

    for (file_id, file) in &fixture.files {
        file_set.insert(*file_id, file.path.clone());
        db.set_file_text(*file_id, &file.content);
    }

    let source_root = SourceRoot::new_local(file_set);
    db.set_source_root(SourceRootId(0), source_root);
    for file_id in fixture.files.keys() {
        db.set_file_source_root(*file_id, SourceRootId(0));
    }

    let file_id = *fixture.files.keys().last().expect("fixture should contain a test file");
    let config = DiagnosticsConfig::all_enabled();
    let provider = SalsaProvider::new(&db, None);
    let ctx = DiagnosticsContext::new(&config, file_id, &provider);

    ide_diagnostics::diagnostics(&ctx)
}
