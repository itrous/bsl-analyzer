//! A document journal as a query source: a missing one is reported, an existing one stays silent.
//! Journals are known by name only, so what lies inside an existing journal is never judged.

use std::sync::Arc;

use bsl_metadata::{Configuration, MdoType, MetadataObject};

use crate::diagnostics::SdblDiagnostic;
use crate::lower::lower_sdbl_to_hir;

fn config(journals: Option<&[&str]>) -> Configuration {
    let mut config = Configuration::new("TestConfig");
    config.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Проекты"));
    if let Some(names) = journals {
        config.set_document_journals(names.iter().map(|name| name.to_string()).collect());
    }
    config
}

fn diagnostics(config: Configuration, query: &str) -> Vec<SdblDiagnostic> {
    let ast = parser::parse_sdbl(query);
    lower_sdbl_to_hir(&ast, Some(Arc::new(config))).all_diagnostics().cloned().collect()
}

fn missing_sources(config: Configuration, query: &str) -> Vec<String> {
    diagnostics(config, query)
        .into_iter()
        .filter_map(|d| match d {
            SdblDiagnostic::QueryToMissingMetadata { table_name, .. } => Some(table_name),
            _ => None,
        })
        .collect()
}

const LISTED: &[&str] = &["ЖурналПродаж"];

#[test]
fn a_missing_journal_as_the_source_is_reported_once() {
    assert_eq!(
        missing_sources(
            config(Some(LISTED)),
            "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.НетТакогоЖурнала КАК Ж"
        ),
        ["ЖурналДокументов.НетТакогоЖурнала"]
    );
}

#[test]
fn an_existing_journal_is_silent_in_every_spelling() {
    for query in [
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.ЖурналПродаж КАК Ж",
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.жУрналпродаж КАК Ж",
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ DocumentJournal.ЖурналПродаж КАК Ж",
        "ВЫБРАТЬ Ж.ЧтоУгодноЕщё КАК Поле ИЗ ЖурналДокументов.ЖурналПродаж КАК Ж",
    ] {
        assert_eq!(diagnostics(config(Some(LISTED)), query), [], "{query}");
    }
}

#[test]
fn a_missing_journal_in_the_english_spelling_is_reported() {
    assert_eq!(
        missing_sources(
            config(Some(LISTED)),
            "SELECT J.Ref AS Ref FROM DocumentJournal.NoSuchJournal AS J"
        ),
        ["DocumentJournal.NoSuchJournal"]
    );
}

#[test]
fn a_journal_in_a_join_behaves_as_in_from() {
    let join = |journal: &str| {
        format!(
            "ВЫБРАТЬ П.Ссылка КАК Ссылка ИЗ Справочник.Проекты КАК П \
             ЛЕВОЕ СОЕДИНЕНИЕ ЖурналДокументов.{journal} КАК Ж ПО ИСТИНА"
        )
    };
    assert_eq!(
        missing_sources(config(Some(LISTED)), &join("НетТакогоЖурнала")),
        ["ЖурналДокументов.НетТакогоЖурнала"]
    );
    assert_eq!(missing_sources(config(Some(LISTED)), &join("ЖурналПродаж")), Vec::<String>::new());
}

#[test]
fn a_journal_in_a_nested_query_behaves_as_in_from() {
    let nested = |journal: &str| {
        format!(
            "ВЫБРАТЬ В.Ссылка КАК Ссылка ИЗ (ВЫБРАТЬ Ж.Ссылка КАК Ссылка \
             ИЗ ЖурналДокументов.{journal} КАК Ж) КАК В"
        )
    };
    assert_eq!(
        missing_sources(config(Some(LISTED)), &nested("НетТакогоЖурнала")),
        ["ЖурналДокументов.НетТакогоЖурнала"]
    );
    assert_eq!(
        missing_sources(config(Some(LISTED)), &nested("ЖурналПродаж")),
        Vec::<String>::new()
    );
}

#[test]
fn a_missing_journal_is_reported_in_a_union_branch() {
    assert_eq!(
        missing_sources(
            config(Some(LISTED)),
            "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.ЖурналПродаж КАК Ж \
             ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.Нет КАК Ж"
        ),
        ["ЖурналДокументов.Нет"]
    );
}

/// "No journals" is a claim only a scanned root can make: a configuration that was never
/// scanned for them cannot tell a missing journal from an unlisted one, so it says nothing.
#[test]
fn a_configuration_never_scanned_for_journals_stays_silent() {
    assert_eq!(
        missing_sources(
            config(None),
            "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.НетТакогоЖурнала КАК Ж"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn a_scanned_root_without_journals_reports_every_journal() {
    assert_eq!(
        missing_sources(
            config(Some(&[])),
            "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.ЖурналПродаж КАК Ж"
        ),
        ["ЖурналДокументов.ЖурналПродаж"]
    );
}

#[test]
fn a_missing_journal_is_reported_under_the_lexer_case_folding() {
    let query = "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументо\u{1C80}.Нет КАК Ж";
    assert_eq!(missing_sources(config(Some(LISTED)), query), ["ЖурналДокументо\u{1C80}.Нет"]);
}

#[test]
fn graph_lowering_does_not_check_document_journals() {
    let held = config(Some(LISTED));
    let ast = parser::parse_sdbl("SELECT J.Ref AS Ref FROM DocumentJournal.NoSuchJournal AS J");
    let graph = crate::lower::lower_sdbl_to_hir_for_graph(&ast, Some(&held));
    assert!(!graph
        .all_diagnostics()
        .any(|d| matches!(d, SdblDiagnostic::QueryToMissingMetadata { .. })));
}

/// Control for the whole file: the neighbouring sources keep their verdicts.
#[test]
fn catalogs_keep_their_verdicts_next_to_journals() {
    assert_eq!(
        missing_sources(
            config(Some(LISTED)),
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Нет КАК Т"
        ),
        ["Справочник.Нет"]
    );
    assert_eq!(
        missing_sources(
            config(Some(LISTED)),
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Проекты КАК Т"
        ),
        Vec::<String>::new()
    );
}
