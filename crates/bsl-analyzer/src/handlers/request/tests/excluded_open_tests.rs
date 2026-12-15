//! A document the client opened is analysed even when `[source].exclude` covers its path:
//! the exclusion keeps a directory out of the index, it does not hide what the user is
//! looking at. Only a path the analyser would discover on its own stays excluded.

use lsp_types::{
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DocumentDiagnosticParams,
    DocumentDiagnosticReport, DocumentDiagnosticReportResult, TextDocumentIdentifier,
    TextDocumentItem, Url,
};

use super::*;

const TEXT: &str = "Процедура Проверка()\n    Х = Х;\nКонецПроцедуры\n";

fn open(state: &mut GlobalState, uri: &Url) {
    crate::handlers::handle_did_open(
        state,
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "bsl".to_owned(),
                version: 1,
                text: TEXT.to_owned(),
            },
        },
    )
    .unwrap();
}

fn close(state: &mut GlobalState, uri: &Url) {
    crate::handlers::handle_did_close(
        state,
        DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri: uri.clone() } },
    )
    .unwrap();
}

/// The pulled items of `uri`, or the refusal text.
fn pull(state: &GlobalState, uri: &Url) -> Result<Vec<lsp_types::Diagnostic>, String> {
    // The dispatcher hands every frozen view the exclusions; the stand's context does not.
    let mut ctx = latency_ctx(state);
    ctx.file_paths = std::mem::take(&mut ctx.file_paths)
        .with_source_exclusions(Arc::clone(&state.source_exclusions));
    let report = handle_document_diagnostic(
        &ctx,
        DocumentDiagnosticParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .map_err(|error| error.to_string())?;
    match report {
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
            Ok(full.full_document_diagnostic_report.items)
        }
        other => panic!("unexpected report: {other:?}"),
    }
}

struct Stand {
    state: GlobalState,
    _dir: tempfile::TempDir,
    excluded_open: Url,
    excluded_sibling: Url,
    outside_excluded: Url,
    excluded_path: std::path::PathBuf,
}

fn stand() -> Stand {
    let mut state = create_test_state();
    state.init_empty_source_root();
    state.vfs_done = true;
    let dir = stdx::test_temp::tempdir().unwrap();
    let hidden_dir = dir.path().join("temp");
    std::fs::create_dir_all(&hidden_dir).unwrap();
    let excluded_path = hidden_dir.join("Opened.bsl");
    let sibling = hidden_dir.join("Sibling.bsl");
    let visible = dir.path().join("Visible.bsl");
    for path in [&excluded_path, &sibling, &visible] {
        std::fs::write(path, TEXT).unwrap();
    }
    state.source_exclusions = Arc::new(project_model::ExcludedPaths::new([hidden_dir]));
    let url = |path: &std::path::Path| Url::from_file_path(path).unwrap();
    Stand {
        excluded_open: url(&excluded_path),
        excluded_sibling: url(&sibling),
        outside_excluded: url(&visible),
        excluded_path,
        state,
        _dir: dir,
    }
}

fn codes(items: &[lsp_types::Diagnostic]) -> Vec<String> {
    let mut codes: Vec<_> =
        items.iter().map(|item| format!("{:?}@{}", item.code, item.range.start.line)).collect();
    codes.sort();
    codes
}

#[test]
fn an_opened_excluded_buffer_yields_what_it_would_yield_outside_the_excluded_directory() {
    let mut stand = stand();
    open(&mut stand.state, &stand.outside_excluded);
    open(&mut stand.state, &stand.excluded_open);

    let outside = pull(&stand.state, &stand.outside_excluded).expect("a buffer outside");
    assert!(!outside.is_empty(), "the fixture text must produce a finding, or this proves nothing");
    let excluded = pull(&stand.state, &stand.excluded_open)
        .unwrap_or_else(|error| panic!("an opened excluded buffer was refused: {error}"));
    assert_eq!(codes(&excluded), codes(&outside));
}

#[test]
fn opening_an_excluded_file_does_not_widen_the_index() {
    let mut stand = stand();
    open(&mut stand.state, &stand.excluded_open);

    let sibling = pull(&stand.state, &stand.excluded_sibling).expect_err("a never opened sibling");
    assert_eq!(
        sibling,
        crate::excluded_document::excluded_from_project(&stand.excluded_sibling).to_string()
    );
    let sibling_path = stand.excluded_sibling.to_file_path().unwrap();
    assert!(
        stand.state.vfs.read().file_id(&vfs::VfsPath::new(sibling_path)).is_none(),
        "the sibling entered the VFS"
    );
    assert_eq!(stand.state.open_files.len(), 1, "only the opened buffer is live");
    let refusal = stand.state.vfs_file_for_url(&stand.excluded_sibling).unwrap_err().to_string();
    assert_eq!(
        refusal,
        crate::excluded_document::excluded_from_project(&stand.excluded_sibling).to_string()
    );
}

#[test]
fn closing_the_buffer_takes_the_excluded_file_out_again() {
    let mut stand = stand();
    open(&mut stand.state, &stand.excluded_open);
    assert!(pull(&stand.state, &stand.excluded_open).is_ok());
    let file_id = stand.state.vfs_file_for_url(&stand.excluded_open).unwrap();

    close(&mut stand.state, &stand.excluded_open);

    assert!(!stand.state.mem_docs.contains(&stand.excluded_open));
    assert!(stand.state.open_files.is_empty());
    assert!(!stand.state.open_file_uri_ids.contains_key(&stand.excluded_open));
    assert!(
        !stand.state.vfs.read().exists(file_id),
        "the closed excluded file stayed live in the VFS"
    );
    let db = stand.state.analysis_host.raw_database();
    let root = db.source_root_input(base_db::BSL_SOURCE_ROOT).root(db);
    assert!(
        root.file_set().file_for_path(&vfs::VfsPath::new(stand.excluded_path.clone())).is_none(),
        "the closed excluded file stayed in the source root"
    );
    assert_eq!(
        pull(&stand.state, &stand.excluded_open).unwrap_err(),
        crate::excluded_document::excluded_from_project(&stand.excluded_open).to_string()
    );
    assert!(stand.state.vfs_file_for_url(&stand.excluded_open).is_err());
}

/// A copy of a common module under an excluded directory, the real module and a file
/// that calls it. The copy's path sorts before the real one (`.tmp` < `src`), which is
/// exactly when a path-ordered index would let the copy answer for the module's name.
struct CopyStand {
    state: GlobalState,
    _dir: tempfile::TempDir,
    real: Url,
    copy: Url,
    consumer: Url,
}

const REAL_MODULE: &str = "Процедура Метод() Экспорт\nКонецПроцедуры\n";
const COPY_MODULE: &str = "Процедура Другой() Экспорт\nКонецПроцедуры\n";
const CONSUMER: &str =
    "Процедура Тест()\n    Общий.Метод();\n    Общий.Другой();\nКонецПроцедуры\n";

fn copy_stand() -> CopyStand {
    let mut state = create_test_state();
    state.init_empty_source_root();
    state.vfs_done = true;
    let dir = stdx::test_temp::tempdir().unwrap();
    let module = |root: &std::path::Path| root.join("CommonModules/Общий/Ext/Module.bsl");
    let hidden_dir = dir.path().join(".tmp");
    let real = module(&dir.path().join("src"));
    let copy = module(&hidden_dir);
    let consumer = dir.path().join("src/Consumer.bsl");
    for (path, text) in [(&real, REAL_MODULE), (&copy, COPY_MODULE), (&consumer, CONSUMER)] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    state.source_exclusions = Arc::new(project_model::ExcludedPaths::new([hidden_dir]));
    let url = |path: &std::path::Path| Url::from_file_path(path).unwrap();
    CopyStand { real: url(&real), copy: url(&copy), consumer: url(&consumer), state, _dir: dir }
}

fn open_text(state: &mut GlobalState, uri: &Url, text: &str) {
    crate::handlers::handle_did_open(
        state,
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "bsl".to_owned(),
                version: 1,
                text: text.to_owned(),
            },
        },
    )
    .unwrap();
}

fn common_module_file(state: &GlobalState) -> Option<vfs::FileId> {
    use hir::DefDatabase as _;
    state
        .analysis_host
        .raw_database()
        .module_index(base_db::BSL_SOURCE_ROOT)
        .resolve_common_module(&hir::Name::new("Общий"))
}

fn full(items: &[lsp_types::Diagnostic]) -> Vec<String> {
    let mut items: Vec<_> = items
        .iter()
        .map(|item| format!("{:?}@{}: {}", item.code, item.range.start.line, item.message))
        .collect();
    items.sort();
    items
}

#[test]
fn an_opened_excluded_copy_of_a_module_changes_no_other_file() {
    let mut stand = copy_stand();
    open_text(&mut stand.state, &stand.real, REAL_MODULE);
    open_text(&mut stand.state, &stand.consumer, CONSUMER);
    let real_id = stand.state.vfs_file_for_url(&stand.real).unwrap();
    assert_eq!(common_module_file(&stand.state), Some(real_id));
    let before = full(&pull(&stand.state, &stand.consumer).unwrap());

    open_text(&mut stand.state, &stand.copy, COPY_MODULE);
    let copy_id = stand.state.vfs_file_for_url(&stand.copy).unwrap();
    {
        let db = stand.state.analysis_host.raw_database();
        let root = db.source_root_input(base_db::BSL_SOURCE_ROOT).root(db);
        assert!(root.file_set().path_for_file(&copy_id).is_some(), "the copy is analysed");
        assert!(root.is_detached(copy_id), "the copy is not part of the project");
    }
    assert!(pull(&stand.state, &stand.copy).is_ok(), "the copy itself is analysed");
    assert_eq!(
        common_module_file(&stand.state),
        Some(real_id),
        "the excluded copy answered for the module's name"
    );
    assert_eq!(
        full(&pull(&stand.state, &stand.consumer).unwrap()),
        before,
        "opening the excluded copy changed another file's diagnostics"
    );

    close(&mut stand.state, &stand.copy);
    assert_eq!(common_module_file(&stand.state), Some(real_id));
    assert_eq!(full(&pull(&stand.state, &stand.consumer).unwrap()), before);
}
