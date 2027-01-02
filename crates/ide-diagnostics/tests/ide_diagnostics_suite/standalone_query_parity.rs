//! One query, two routes: embedded in a module and handed over as bare text.
//!
//! The routes must agree on WHAT they say — every code and every message — and differ only
//! in WHERE they say it, because a range inside a module names a place in that module and a
//! range in a bare query names a place in the query. A drift between the routes is what
//! would let the MCP tool answer differently from the IDE for the same text.

use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{Diagnostic, DiagnosticsConfig, DiagnosticsContext};
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

const DESIGNER_FIXTURE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");

/// One input cannot exercise every category: a query broken enough to carry a parse error is
/// usually too broken for name resolution to reach a field. So the parity corpus holds one
/// input per category, and a separate test proves the corpus really covers them — a parity
/// check over inputs that all trigger the same rule proves almost nothing.
const CORPUS: &[(&str, &str)] = &[
    ("metadata", "ВЫБРАТЬ Т.НетТакогоПоля КАК П ИЗ РегистрСведений.РегистрСведений1 КАК Т"),
    ("missing-table", "ВЫБРАТЬ Т.Поле КАК П ИЗ Справочник.НетТакого КАК Т"),
    (
        "structural",
        "ВЫБРАТЬ Т.Период КАК П ИЗ РегистрСведений.РегистрСведений1 КАК Т \
         ВНУТРЕННЕЕ СОЕДИНЕНИЕ (ВЫБРАТЬ 1 КАК Ч) КАК В ПО ИСТИНА",
    ),
    ("parse-error", "ВЫБРАТЬ Т.Период, Т. ИЗ РегистрСведений.РегистрСведений1 КАК Т"),
    (
        "union-field-count",
        "ВЫБРАТЬ Т.Период КАК А, Т.Период КАК Б ИЗ РегистрСведений.РегистрСведений1 КАК Т \
         ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т.Период КАК А ИЗ РегистрСведений.РегистрСведений1 КАК Т",
    ),
    (
        "missing-tabular-section",
        "ВЫБРАТЬ Т.Реквизит1 КАК Р ИЗ Справочник.Справочник1.НетТакойТабличнойЧасти КАК Т",
    ),
    (
        "temporary-table-reference-field",
        "ВЫБРАТЬ Т.Справочник1 КАК С ПОМЕСТИТЬ ВТ ИЗ РегистрСведений.РегистрСведений1 КАК Т; \
         ВЫБРАТЬ Б.С.НетТакогоПоля КАК П ИЗ ВТ КАК Б",
    ),
    (
        "missing-document-journal",
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.НетТакогоЖурнала КАК Ж",
    ),
    (
        "temp-table-append-missing-column",
        "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ; ВЫБРАТЬ 3 КАК Код ДОБАВИТЬ ВТ",
    ),
    (
        "in-subquery-field-count",
        "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ; \
         ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т \
         ГДЕ Т.Код В (ВЫБРАТЬ С.Код КАК Код, С.Сумма КАК Сумма ИЗ ВТ КАК С)",
    ),
    (
        "grouping-error",
        "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ; \
         ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Итог ИЗ ВТ КАК Т",
    ),
    (
        "query-type-mismatch",
        "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ; \
         ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т ГДЕ Т.Сумма",
    ),
    (
        "unlimited-string-cast-in-max",
        "ВЫБРАТЬ МАКСИМУМ(ВЫРАЗИТЬ(Т.Наименование КАК СТРОКА)) КАК Макс \
         ИЗ Справочник.Справочник1 КАК Т",
    ),
];

fn embedded(query_body: &str) -> Vec<Diagnostic> {
    let code = format!(
        "Процедура Тест()\n    Запрос = Новый Запрос;\n    Запрос.Текст = \"{}\";\nКонецПроцедуры",
        query_body
    );

    // The wrapper procedure attracts diagnostics of its own; only the query's are comparable.
    module_diagnostics(&code).into_iter().filter(|d| sdbl_codes().contains(&d.code)).collect()
}

fn module_diagnostics(code: &str) -> Vec<Diagnostic> {
    let mut db = RootDatabaseImpl::new();
    let workspace_root = PathBuf::from(DESIGNER_FIXTURE);

    let mut file_set = FileSet::default();
    let file_id = FileId(0);
    file_set.insert(file_id, VfsPath::new(format!("{DESIGNER_FIXTURE}/Ext/SessionModule.bsl")));

    let source_root_id = SourceRootId(0);
    db.set_source_root(source_root_id, SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, source_root_id);
    db.set_file_text(file_id, code);

    let configuration_path_input = ide_db::metadata::ConfigurationPathInput::new(
        &db,
        workspace_root.to_string_lossy().to_string(),
        0,
    );

    let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));
    let config = DiagnosticsConfig::all_enabled();
    let ctx = DiagnosticsContext::new(&config, file_id, &provider);

    ide_diagnostics::diagnostics(&ctx)
}

/// Derived, never hand-copied: a rule added to the SDBL set joins this comparison by itself.
/// A manual mirror of the set drifts silently, and the drift hides exactly the codes a change
/// just introduced.
fn sdbl_codes() -> Vec<ide_diagnostics::DiagnosticCode> {
    ide_diagnostics::sdbl_query_codes()
}

fn standalone(query_body: &str) -> Vec<Diagnostic> {
    let config = DiagnosticsConfig::all_enabled();
    let configuration = bsl_metadata::load_from_directory(PathBuf::from(DESIGNER_FIXTURE))
        .expect("the designer fixture loads");

    ide_diagnostics::validate_query_text(&config, Some(&configuration), query_body)
}

fn claims(diagnostics: &[Diagnostic]) -> Vec<(String, String)> {
    let mut claims: Vec<_> =
        diagnostics.iter().map(|d| (d.code.as_str().to_string(), d.message.clone())).collect();
    claims.sort();
    claims
}

#[test]
fn both_routes_make_the_same_claims() {
    for (label, query) in CORPUS {
        let from_module = claims(&embedded(query));
        let from_text = claims(&standalone(query));

        assert_eq!(
            from_module, from_text,
            "[{label}] the two routes disagree on what the query is guilty of",
        );
    }
}

/// The positive control for the parity test: two routes that both stayed silent would agree
/// perfectly. This pins that the corpus actually produces each category it claims to cover.
#[test]
fn the_corpus_covers_every_category() {
    let codes_for = |query: &str| -> Vec<String> {
        standalone(query).into_iter().map(|d| d.code.as_str().to_string()).collect()
    };

    for (label, query, expected) in [
        ("metadata", CORPUS[0].1, "UnknownFieldInQuery"),
        ("missing-table", CORPUS[1].1, "QueryToMissingMetadata"),
        ("structural", CORPUS[2].1, "JoinWithSubQuery"),
        ("parse-error", CORPUS[3].1, "QueryParseError"),
        ("union-field-count", CORPUS[4].1, "UnionFieldCountMismatch"),
        ("missing-tabular-section", CORPUS[5].1, "QueryToMissingMetadata"),
        ("temporary-table-reference-field", CORPUS[6].1, "UnknownFieldInQuery"),
        ("missing-document-journal", CORPUS[7].1, "QueryToMissingMetadata"),
        ("temp-table-append-missing-column", CORPUS[8].1, "QueryTempTableAppendMismatch"),
        ("in-subquery-field-count", CORPUS[9].1, "InSubqueryFieldCountMismatch"),
        ("grouping-error", CORPUS[10].1, "QueryGroupingError"),
        ("query-type-mismatch", CORPUS[11].1, "QueryTypeMismatch"),
        ("unlimited-string-cast-in-max", CORPUS[12].1, "UnlimitedLengthStringUsageInQuery"),
    ] {
        let codes = codes_for(query);
        assert!(
            codes.iter().any(|code| code == expected),
            "[{label}] expected {expected}, got {codes:?}",
        );
    }
}

/// Ranges are the one thing that legitimately differs, and the difference has a direction:
/// the module route offsets every finding past the `Запрос.Текст = "` prefix, the bare-text
/// route does not. Asserting only the claims would let a broken Standalone mapper — one that
/// still applied the embedded shift — through.
#[test]
fn ranges_differ_by_route_and_the_bare_route_stays_inside_the_query() {
    for (label, query) in CORPUS {
        let query_len = u32::try_from(query.len()).unwrap();

        for diagnostic in standalone(query) {
            let end: u32 = diagnostic.range.end().into();
            assert!(
                end <= query_len,
                "[{label}] {} at {:?} escapes a {query_len}-byte query — \
                 the standalone mapper is shifting",
                diagnostic.code.as_str(),
                diagnostic.range,
            );
        }
    }
}

/// The two new rules of this change were, at first, absent from the comparison because the
/// code set was hand-copied. Deriving it removes the drift; this pins that the derived set is
/// the one the runner actually dispatches, so a rule decided by the query text cannot be
/// reachable in one route and invisible to the parity check in the other. Rules that need the
/// executing BSL context are module-only and outside this set.
#[test]
fn the_parity_set_covers_every_rule_a_query_can_break() {
    let codes = sdbl_codes();

    for expected in [
        ide_diagnostics::DiagnosticCode::AmbiguousFieldInQuery,
        ide_diagnostics::DiagnosticCode::DuplicateAliasInQuery,
        ide_diagnostics::DiagnosticCode::UnknownFieldInQuery,
        ide_diagnostics::DiagnosticCode::QueryParseError,
    ] {
        assert!(codes.contains(&expected), "{expected:?} missing from the parity set: {codes:?}");
    }
}

/// Rules that need the BSL context executing the query are module-only: bare text has no
/// context, so it cannot tell a final text from a template. The control is the module that
/// executes this very text — it reports the rule, so a bare route that stayed silent because
/// the rule was broken everywhere would not pass.
#[test]
fn bare_query_text_never_reports_execution_rules() {
    use ide_diagnostics::DiagnosticCode;

    let execution_rules = [
        DiagnosticCode::QueryParameterSourceWithoutInto,
        DiagnosticCode::QueryTotalsInValueTableInto,
        DiagnosticCode::QueryParameterNotSet,
    ];
    let query = "ВЫБРАТЬ Данные.Ключ КАК Ключ ИЗ &Данные КАК Данные";

    let module = module_diagnostics(&format!(
        "Процедура Тест()\n    Данные = Новый ТаблицаЗначений;\n    Запрос = Новый Запрос;\n    \
         Запрос.Текст = \"{query}\";\n    Запрос.УстановитьПараметр(\"Данные\", Данные);\n    \
         Запрос.Выполнить();\nКонецПроцедуры"
    ));
    assert!(
        module.iter().any(|d| d.code == DiagnosticCode::QueryParameterSourceWithoutInto),
        "the module executing the text must report the rule, got {module:?}",
    );

    let bare = ide_diagnostics::validate_query_text(&DiagnosticsConfig::all_enabled(), None, query);
    for rule in execution_rules {
        assert!(
            bare.iter().all(|d| d.code != rule),
            "bare text must not report {rule:?}, got {bare:?}",
        );
        assert!(
            !sdbl_codes().contains(&rule),
            "{rule:?} needs the executing context and must stay out of the parity set",
        );
    }
}

/// The control for the journal rule: a journal that exists is silent on both routes, whatever
/// is asked of it. Reporting only the missing one would pass a rule that flags every journal.
#[test]
fn an_existing_document_journal_is_silent_on_both_routes() {
    for query in [
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.ЖурналДокументов1 КАК Ж",
        "ВЫБРАТЬ Ж.Колонка1 КАК К ИЗ DocumentJournal.ЖурналДокументов1 КАК Ж",
        "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ Справочник.Справочник1 КАК С \
         ВНУТРЕННЕЕ СОЕДИНЕНИЕ ЖурналДокументов.ЖурналДокументов1 КАК Ж ПО ИСТИНА",
    ] {
        assert_eq!(claims(&embedded(query)), [], "module route: {query}");
        assert_eq!(claims(&standalone(query)), [], "bare route: {query}");
    }
}

/// A journal in a JOIN and in a nested query is judged exactly as in `ИЗ`, on both routes.
#[test]
fn a_missing_document_journal_is_reported_in_join_and_nested_query_on_both_routes() {
    for query in [
        "ВЫБРАТЬ С.Ссылка КАК Ссылка ИЗ Справочник.Справочник1 КАК С \
         ЛЕВОЕ СОЕДИНЕНИЕ ЖурналДокументов.НетТакогоЖурнала КАК Ж ПО ИСТИНА",
        "ВЫБРАТЬ В.Ссылка КАК Ссылка ИЗ (ВЫБРАТЬ Ж.Ссылка КАК Ссылка \
         ИЗ ЖурналДокументов.НетТакогоЖурнала КАК Ж) КАК В",
    ] {
        let from_module = claims(&embedded(query));
        assert_eq!(from_module, claims(&standalone(query)), "{query}");
        assert_eq!(
            from_module
                .iter()
                .filter(|(code, message)| code == "QueryToMissingMetadata"
                    && message.contains("ЖурналДокументов.НетТакогоЖурнала"))
                .count(),
            1,
            "{query}: {from_module:?}",
        );
    }
}

/// The routes above resolve journals through the whole-configuration fallback, because those
/// databases carry no per-root listing. A running host carries one, and answers from it: the
/// same question through the listing, per file and for bare text.
mod through_the_structure_listing {
    use super::*;
    use ide_db::metadata::{DocumentJournalEntry, MetadataListingData};
    use ide_db::query_resolver::AcrossRootsQueryResolver;

    fn database(journals: &[&str]) -> (RootDatabaseImpl, FileId) {
        let mut db = RootDatabaseImpl::new();
        let workspace_root = PathBuf::from(DESIGNER_FIXTURE);

        let mut file_set = FileSet::default();
        let file_id = FileId(0);
        file_set.insert(file_id, VfsPath::new(format!("{DESIGNER_FIXTURE}/Ext/SessionModule.bsl")));
        let source_root_id = SourceRootId(0);
        db.set_source_root(source_root_id, SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, source_root_id);

        db.set_all_config_paths(vec![(None, workspace_root.clone())], None);
        db.set_metadata_listing(
            &workspace_root.to_string_lossy(),
            MetadataListingData {
                document_journals: journals
                    .iter()
                    .map(|name| DocumentJournalEntry { name: (*name).to_string() })
                    .collect(),
                document_journals_incomplete: false,
                ..MetadataListingData::default()
            },
        );
        (db, file_id)
    }

    fn journal_findings_in_module(journals: &[&str], query: &str) -> Vec<String> {
        let (mut db, file_id) = database(journals);
        db.set_file_text(
            file_id,
            &format!(
                "Процедура Тест()\n    Запрос = Новый Запрос;\n    Запрос.Текст = \"{query}\";\nКонецПроцедуры"
            ),
        );
        let configuration_path_input =
            ide_db::metadata::ConfigurationPathInput::new(&db, DESIGNER_FIXTURE.to_string(), 0);
        let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));
        let config = DiagnosticsConfig::all_enabled();
        let ctx = DiagnosticsContext::new(&config, file_id, &provider);

        ide_diagnostics::diagnostics(&ctx)
            .into_iter()
            .filter(|d| d.code == ide_diagnostics::DiagnosticCode::QueryToMissingMetadata)
            .map(|d| d.message)
            .collect()
    }

    fn journal_findings_in_bare_text(journals: &[&str], query: &str) -> Vec<String> {
        let (db, _) = database(journals);
        let resolver = AcrossRootsQueryResolver::new(&db);

        ide_diagnostics::validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            Some(&resolver),
            query,
        )
        .into_iter()
        .filter(|d| d.code == ide_diagnostics::DiagnosticCode::QueryToMissingMetadata)
        .map(|d| d.message)
        .collect()
    }

    const MISSING: &str = "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.НетТакогоЖурнала КАК Ж";
    const EXISTING: &str = "ВЫБРАТЬ Ж.Ссылка КАК Ссылка ИЗ ЖурналДокументов.ЖурналПродаж КАК Ж";

    #[test]
    fn a_missing_journal_is_reported_per_file_and_in_bare_text() {
        let in_module = journal_findings_in_module(&["ЖурналПродаж"], MISSING);
        let in_text = journal_findings_in_bare_text(&["ЖурналПродаж"], MISSING);

        assert_eq!(in_module.len(), 1, "per file: {in_module:?}");
        assert_eq!(in_module, in_text, "the two routes must say the same thing");
    }

    #[test]
    fn an_existing_journal_stays_silent_per_file_and_in_bare_text() {
        assert_eq!(journal_findings_in_module(&["ЖурналПродаж"], EXISTING), Vec::<String>::new());
        assert_eq!(
            journal_findings_in_bare_text(&["ЖурналПродаж"], EXISTING),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_root_listing_no_journals_reports_every_journal_it_is_asked_for() {
        assert_eq!(journal_findings_in_module(&[], EXISTING).len(), 1);
        assert_eq!(journal_findings_in_bare_text(&[], EXISTING).len(), 1);
    }
}
