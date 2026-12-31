//! Platform help selection for every command that analyzes or serves platform
//! docs. It runs before the first platform lookup, so the configured source —
//! not the build default — serves the whole process. The LSP server answers its
//! client while the help loads and opens the workspace once it is in place.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use project_model::{ExcludedPaths, ProjectConfig};

use crate::global_state::{GlobalState, Task};
use crate::lsp::Progress;

/// Names the progress token; the workspace load reports under a token of its own.
const PROGRESS_TITLE: &str = "Platform help";

/// Workspace open waiting for an active source pause to clear before running
/// `set_workspace_root` on the event loop.
#[derive(Debug)]
pub(crate) struct PendingWorkspaceOpen {
    pub(crate) root: PathBuf,
    pub(crate) initial_exclusions: ExcludedPaths,
}

/// Selects the platform help of the project at `root` (or of the explicit config
/// file). An unreadable config leaves the build default in place; the command
/// reports the config error itself when it loads the project.
pub fn bootstrap_for_root(root: &Path, explicit_config: Option<&Path>) {
    let config = match explicit_config {
        Some(path) => ProjectConfig::load_from_file(path).map(Some),
        None => ProjectConfig::load(root),
    };
    match config {
        Ok(config) => {
            platform_help::bootstrap(config.as_ref(), root);
        }
        Err(error) => {
            tracing::warn!(%error, "project config unreadable; platform help uses the default source");
            platform_help::bootstrap(None, root);
        }
    }
}

/// Selects the platform help from an optional already loaded project config.
pub fn bootstrap_optional(config: Option<&ProjectConfig>, root: &Path) {
    platform_help::bootstrap(config, root);
}

/// Active process-wide platform help snapshot after bootstrap.
pub fn active_platform_data() -> bsl_platform::ProcessPlatform {
    bsl_platform::ProcessPlatform::instance()
}

/// Reports a warning when `config` requests a different help source than the
/// one active in this process.
pub fn source_change_warning(config: &ProjectConfig, root: &Path) -> Option<String> {
    platform_help::source_change_warning(Some(config), root)
}

/// Primes the configured external URL help cache if it is cold.
pub fn prime_external_cache(config: &ProjectConfig, root: &Path) {
    platform_help::prime_external_cache(Some(config), root);
}

/// Stable 32-byte identity digest for the configured platform help source.
pub fn source_identity_fingerprint(
    config: &ProjectConfig,
    root: &Path,
    include_bundled_version: bool,
) -> [u8; 32] {
    platform_help::source_identity_fingerprint(Some(config), root, include_bundled_version)
}

/// Output paths owned by the configured platform help source.
pub fn output_paths(config: &ProjectConfig, root: &Path) -> std::io::Result<Vec<PathBuf>> {
    platform_help::output_paths_for_config(Some(config), root)
}

/// Prepares a platform help package for publication and returns its pretty-printed
/// JSON manifest.
pub fn prepare_package_manifest_json(
    hbk_dir: Option<&Path>,
    corpus: Option<&Path>,
    output: &Path,
    corpus_id: &str,
    platform_version: Option<&str>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let input = match (hbk_dir, corpus) {
        (Some(dir), None) => platform_help::PackageInput::Archives(dir),
        (None, Some(corpus)) => platform_help::PackageInput::CorpusJson(corpus),
        _ => return Err("exactly one of --hbk-dir or --corpus is required".into()),
    };
    let manifest = platform_help::prepare_package(input, output, corpus_id, platform_version)?;
    Ok(serde_json::to_string_pretty(&manifest)?)
}

fn begin_help_progress(state: &mut GlobalState) {
    if state.supports_work_done_progress {
        state.report_progress(
            PROGRESS_TITLE,
            Progress::Begin,
            Some("Loading platform help...".into()),
            None,
        );
        state.help_progress_active = true;
    }
}

/// Seeds pre-open exclusion and `extends` tracking from the startup config before
/// the event loop starts handling notifications during the help wait.
pub(crate) fn init_pending_workspace(
    state: &mut GlobalState,
    root: &Path,
    config: Option<&ProjectConfig>,
) -> ExcludedPaths {
    let initial_exclusions =
        config.and_then(|config| config.source_exclusions(root).ok()).unwrap_or_default();
    state.source_exclusions = Arc::new(initial_exclusions.clone());
    state.pending_help_workspace_root = Some(root.to_path_buf());
    state.config_extends_paths = match config {
        Some(cfg) => cfg
            .extends_chain()
            .iter()
            .map(|parent| project_model::config_extends_spelling(parent))
            .collect(),
        None => {
            project_model::workspace_config_extends_paths_unless_paused(root).unwrap_or_default()
        }
    };
    initial_exclusions
}

/// Loads the platform help of the workspace on a thread of its own, so that unpacking
/// it holds back neither the answer to `initialize` nor the requests that need no help.
/// Until [`open_workspace`] runs, the session serves as one whose workspace is loading.
pub(crate) fn load_beside_the_event_loop(
    state: &mut GlobalState,
    config: Option<ProjectConfig>,
    workspace_root: Option<PathBuf>,
) {
    let initial_exclusions =
        workspace_root.as_deref().map(|root| init_pending_workspace(state, root, config.as_ref()));
    begin_help_progress(state);
    let help_root =
        workspace_root.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    // Only the task channel goes to the thread: a clone of the client's channel would
    // keep a session that ends meanwhile from closing its output.
    let tasks = state.task_pool.pool.sender.clone();
    platform_help::bootstrap_in_background(config, help_root, move || {
        let _ = tasks.send(Task::PlatformHelpLoaded { workspace_root, initial_exclusions });
    });
}

fn workspace_open_paused(root: &Path) -> bool {
    stdx::read_gate::is_paused_fresh(root)
        || stdx::read_gate::is_paused_tree(root)
        || project_model::workspace_config_extends_paused(root)
}

fn promote_opened_after_paused_save(state: &mut GlobalState) {
    for uri in std::mem::take(&mut state.pending_opened_after_paused_save) {
        if state.mem_docs.contains(&uri)
            && crate::handlers::notification::is_excluded_document(state, &uri)
        {
            state.client_named_excluded.insert(uri);
        }
    }
}

/// Applies a project config saved before the workspace opens so documents opened
/// before vs. after the save follow the same exclusion asymmetry as a live reload.
pub(crate) fn refresh_pending_exclusions(
    state: &mut GlobalState,
    root: &Path,
    saved_path: Option<&Path>,
) {
    let _refuse = stdx::read_gate::refuse_pause_on_this_thread();
    if saved_path.is_some_and(stdx::read_gate::is_paused_fresh)
        || stdx::read_gate::is_paused_fresh(root)
        || stdx::read_gate::is_paused_tree(root)
    {
        state.pending_paused_exclusions_refresh = true;
        return;
    }
    let Some(extends_paths) = project_model::workspace_config_extends_paths_unless_paused(root)
    else {
        state.pending_paused_exclusions_refresh = true;
        return;
    };
    let loaded = ProjectConfig::load(root);
    if stdx::read_gate::take_pause_refusal() {
        state.pending_paused_exclusions_refresh = true;
        return;
    }
    state.config_extends_paths = extends_paths;
    state.pending_paused_exclusions_refresh = false;
    let Ok(config) = loaded else { return };
    let new_exclusions = match config {
        Some(cfg) => match cfg.source_exclusions(root) {
            Ok(exclusions) => exclusions,
            Err(_) => return,
        },
        None => ExcludedPaths::default(),
    };
    state.source_exclusions = Arc::new(new_exclusions);
    promote_opened_after_paused_save(state);
    crate::handlers::notification::forget_lifted_client_named(state);
    state.evict_excluded_sources();
    state.readmit_open_documents();
    state.sync_detached_sources();
}

/// Retries a pre-open exclusion refresh that was deferred by a source pause.
pub(crate) fn flush_pending_exclusions(state: &mut GlobalState) {
    if !state.pending_paused_exclusions_refresh || state.workspace_root.is_some() {
        return;
    }
    let Some(root) = state.pending_help_workspace_root.clone() else {
        state.pending_paused_exclusions_refresh = false;
        state.pending_opened_after_paused_save.clear();
        return;
    };
    refresh_pending_exclusions(state, &root, None);
}

fn finish_open_workspace(
    state: &mut GlobalState,
    root: PathBuf,
    initial_exclusions: ExcludedPaths,
) {
    match state.try_set_workspace_root_unless_paused(root.clone()) {
        Ok(false) => {
            tracing::info!(?root, "workspace open deferred while source pause is active");
            state.pending_paused_workspace_open =
                Some(PendingWorkspaceOpen { root, initial_exclusions });
            return;
        }
        Ok(true) => {}
        Err(e) => {
            state.pending_help_workspace_root = None;
            state.pending_paused_exclusions_refresh = false;
            state.pending_opened_after_paused_save.clear();
            state.show_error_message(format!(
                "bsl-analyzer: invalid project, analysis unavailable: {e}"
            ));
            // Keep the readiness gate closed: this workspace was rejected, so no
            // loader completion can establish a valid analysis substrate.
            state.update_diagnostics_config();
            return;
        }
    }
    state.pending_help_workspace_root = None;
    state.pending_paused_exclusions_refresh = false;
    promote_opened_after_paused_save(state);
    crate::handlers::notification::forget_lifted_client_named(state);
    crate::handlers::notification::name_documents_excluded_at_startup(state, &initial_exclusions);
    // Evict both excluded files closed while the help was loading and open buffers
    // newly covered by a config edit that landed before the workspace opened, and
    // restore buffers whose temporary exclusion was lifted before the project opened.
    state.evict_excluded_sources();
    state.readmit_open_documents();
    state.sync_detached_sources();
}

/// Starts loading the workspace once the platform help is in place: reading a project
/// and its metadata looks the platform up.
pub(crate) fn open_workspace(
    state: &mut GlobalState,
    workspace_root: Option<PathBuf>,
    initial_exclusions: Option<ExcludedPaths>,
) {
    if state.help_progress_active {
        state.report_progress(PROGRESS_TITLE, Progress::End, None, None);
        state.help_progress_active = false;
    }
    if state.shutdown_requested {
        state.pending_help_workspace_root = None;
        state.pending_paused_exclusions_refresh = false;
        state.pending_opened_after_paused_save.clear();
        return;
    }
    let Some(root) = workspace_root else {
        state.pending_help_workspace_root = None;
        state.pending_paused_exclusions_refresh = false;
        state.pending_opened_after_paused_save.clear();
        tracing::warn!("No workspace root provided by client");
        state.update_diagnostics_config();
        // Without a workspace root no VFS loader runs, so no `Finished` event
        // will ever flip this flag — mark the (empty) workspace as loaded or
        // diagnostics would stay deferred forever.
        state.vfs_done = true;
        crate::server::replay_documents_opened_during_the_load(state);
        return;
    };
    let initial_exclusions = initial_exclusions.unwrap_or_default();
    finish_open_workspace(state, root, initial_exclusions);
}

/// Completes a workspace open (or pre-open exclusion refresh) deferred by a source pause
/// once the pause clears.
pub(crate) fn flush_paused_workspace_open(state: &mut GlobalState) {
    if state.shutdown_requested {
        state.pending_paused_workspace_open = None;
        state.pending_help_workspace_root = None;
        state.pending_paused_exclusions_refresh = false;
        state.pending_opened_after_paused_save.clear();
        return;
    }
    flush_pending_exclusions(state);
    let Some(pending) = state.pending_paused_workspace_open.as_ref() else {
        return;
    };
    if workspace_open_paused(&pending.root) {
        return;
    }
    let Some(pending) = state.pending_paused_workspace_open.take() else {
        return;
    };
    finish_open_workspace(state, pending.root, pending.initial_exclusions);
}

#[cfg(test)]
mod tests {
    use lsp_types::{
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, TextDocumentIdentifier,
        TextDocumentItem, Url,
    };
    use project_model::ProjectConfig;

    use super::{
        begin_help_progress, flush_paused_workspace_open, init_pending_workspace, open_workspace,
    };
    use crate::global_state::{GlobalState, Task};

    const MODULE: &str = "Процедура Тест()\nКонецПроцедуры\n";

    /// Ensures a test that pauses a temp directory clears the process-global
    /// `read_gate` cache on exit (including panics), so sibling tests never see
    /// a stale cached pause.
    struct ResumeOnDrop(std::path::PathBuf);

    impl Drop for ResumeOnDrop {
        fn drop(&mut self) {
            let _ = stdx::read_gate::resume(&self.0);
        }
    }

    /// A session waiting for the platform help, with `uri` opened by the client.
    fn waiting_session(
        uri: &Url,
    ) -> (GlobalState, crossbeam_channel::Receiver<lsp_server::Message>) {
        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        let text_document = TextDocumentItem::new(uri.clone(), "bsl".into(), 1, MODULE.into());
        crate::handlers::handle_did_open(&mut state, DidOpenTextDocumentParams { text_document })
            .unwrap();
        (state, receiver)
    }

    /// No loader runs without a workspace root, so nothing but the arrival of the help
    /// can replay a document opened while it was loading.
    #[test]
    fn without_a_root_a_document_opened_during_the_wait_gets_its_diagnostics() {
        let uri = crate::test_uri::file_uri("Module.bsl");
        let (mut state, _receiver) = waiting_session(&uri);
        assert!(!state.vfs_done, "the session serves as a loading one until the help is in place");
        assert!(!state.diagnostics_tokens.contains_key(&uri), "diagnostics wait for the help");

        open_workspace(&mut state, None, None);

        assert!(state.vfs_done);
        let bound = test_utils::wait::ceiling(std::time::Duration::from_secs(60));
        loop {
            let task = match state.task_pool.receiver.recv_timeout(bound).expect("diagnostics run")
            {
                Task::DiskReadCompleted { task, .. } => *task,
                task => task,
            };
            match task {
                Task::DiagnosticsReady { uri: ready, .. } if ready == uri => break,
                Task::DiagnosticsIncomplete { reason, .. } => panic!("incomplete: {reason:?}"),
                Task::DiagnosticsCancelled { kind, .. } => panic!("cancelled: {kind:?}"),
                _ => continue,
            }
        }
    }

    /// The exclusions are known only with the project, which now opens after the client
    /// may have opened a document they cover: it stays a buffer the client named.
    #[test]
    fn an_excluded_document_opened_during_the_wait_is_named_by_the_client() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        std::fs::write(dir.path().join("bsl-analyzer.toml"), "[source]\nexclude = [\"copy\"]\n")
            .unwrap();
        let initial = ProjectConfig::load(dir.path())
            .unwrap()
            .and_then(|cfg| cfg.source_exclusions(dir.path()).ok());
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        assert!(state.client_named_excluded.is_empty(), "the project is not known yet");

        open_workspace(&mut state, Some(dir.path().to_path_buf()), initial);

        assert!(state.project.is_some());
        assert!(state.client_named_excluded.contains(&uri));
    }

    /// An excluded file opened and closed before the project loads must not linger in
    /// the VFS as a disk-backed source once `open_workspace` installs the exclusions.
    #[test]
    fn a_closed_excluded_document_is_evicted_when_the_workspace_opens() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        std::fs::write(dir.path().join("bsl-analyzer.toml"), "[source]\nexclude = [\"copy\"]\n")
            .unwrap();
        let initial = ProjectConfig::load(dir.path())
            .unwrap()
            .and_then(|cfg| cfg.source_exclusions(dir.path()).ok());
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        let vfs_path = vfs::VfsPath::new(module.clone());
        assert!(
            state.vfs.read().file_id(&vfs_path).is_some_and(|id| state.vfs.read().exists(id)),
            "precondition: didClose left the file disk-backed before exclusions were applied"
        );

        open_workspace(&mut state, Some(dir.path().to_path_buf()), initial);

        assert!(
            state.vfs.read().file_id(&vfs_path).is_none_or(|id| !state.vfs.read().exists(id)),
            "closed excluded file must be evicted from VFS"
        );
        assert!(!state.client_named_excluded.contains(&uri));
    }

    /// A document opened before `bsl-analyzer.toml` excluded its directory must be
    /// withdrawn once `open_workspace` loads the updated config, not kept as client-named.
    #[test]
    fn an_exclusion_added_during_the_wait_withdraws_the_open_document() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, receiver) = waiting_session(&uri);

        // Config edit lands while the platform help is still loading.
        std::fs::write(dir.path().join("bsl-analyzer.toml"), "[source]\nexclude = [\"copy\"]\n")
            .unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );

        assert!(state.project.is_some());
        assert!(
            !state.client_named_excluded.contains(&uri),
            "file opened before exclusion existed must not become client-named"
        );
        let vfs_path = vfs::VfsPath::new(module);
        assert!(
            state.vfs.read().file_id(&vfs_path).is_none_or(|id| !state.vfs.read().exists(id)),
            "newly excluded open document must be evicted from VFS"
        );
        let cleared = receiver.try_iter().any(|msg| match msg {
            lsp_server::Message::Notification(n)
                if n.method == "textDocument/publishDiagnostics" =>
            {
                n.params["uri"] == uri.as_str()
                    && n.params["diagnostics"].as_array().is_some_and(Vec::is_empty)
            }
            _ => false,
        });
        assert!(cleared, "withdrawing newly excluded open document clears published diagnostics");
    }

    /// A `.bsl-analyzer/watch-paused` signal placed during the help wait must defer
    /// `set_workspace_root` off the event loop instead of blocking it, and open once lifted.
    #[test]
    fn a_paused_workspace_defers_open_until_unpaused_and_shutdown_drops_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::write(dir.path().join("Module.bsl"), MODULE).unwrap();
        let pause_file = stdx::read_gate::signal_path(dir.path());
        std::fs::create_dir_all(pause_file.parent().unwrap()).unwrap();
        std::fs::write(&pause_file, "").unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.project.is_none(), "paused workspace must not open synchronously");
        assert!(state.pending_paused_workspace_open.is_some());

        // Still paused: flush is a non-blocking no-op.
        flush_paused_workspace_open(&mut state);
        assert!(state.project.is_none());

        // Removing the pause lets the next flush open the workspace.
        std::fs::remove_file(&pause_file).unwrap();
        stdx::read_gate::is_paused_fresh(dir.path());
        flush_paused_workspace_open(&mut state);
        assert!(state.project.is_some(), "workspace opens once pause clears");
        assert!(state.pending_paused_workspace_open.is_none());

        // Shutdown skips opening altogether.
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut shutting_down = GlobalState::new(sender);
        shutting_down.init_empty_source_root();
        shutting_down.shutdown_requested = true;
        open_workspace(
            &mut shutting_down,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(shutting_down.project.is_none());
        assert!(shutting_down.pending_paused_workspace_open.is_none());
    }

    /// A client that did not advertise `window.workDoneProgress` receives neither
    /// `window/workDoneProgress/create` nor `$/progress` for platform help, while a
    /// client that did receives begin and end.
    #[test]
    fn help_progress_follows_client_work_done_progress_capability() {
        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        assert!(!state.supports_work_done_progress);

        begin_help_progress(&mut state);
        assert!(!state.help_progress_active);
        open_workspace(&mut state, None, None);

        let progress_messages: Vec<_> = receiver
            .try_iter()
            .filter(|msg| match msg {
                lsp_server::Message::Request(r) => r.method == "window/workDoneProgress/create",
                lsp_server::Message::Notification(n) => n.method == "$/progress",
                lsp_server::Message::Response(_) => false,
            })
            .collect();
        assert!(
            progress_messages.is_empty(),
            "unexpected progress messages: {progress_messages:?}"
        );

        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.supports_work_done_progress = true;

        begin_help_progress(&mut state);
        assert!(state.help_progress_active);
        open_workspace(&mut state, None, None);
        assert!(!state.help_progress_active);

        let messages: Vec<_> = receiver.try_iter().collect();
        assert!(messages.iter().any(|msg| matches!(
            msg,
            lsp_server::Message::Request(r)
                if r.method == "window/workDoneProgress/create"
                    && r.params["token"] == "bslAnalyzer/Platform help"
        )));
        assert!(messages.iter().any(|msg| matches!(
            msg,
            lsp_server::Message::Notification(n)
                if n.method == "$/progress"
                    && n.params["token"] == "bslAnalyzer/Platform help"
                    && n.params["value"]["kind"] == "begin"
        )));
        assert!(messages.iter().any(|msg| matches!(
            msg,
            lsp_server::Message::Notification(n)
                if n.method == "$/progress"
                    && n.params["token"] == "bslAnalyzer/Platform help"
                    && n.params["value"]["kind"] == "end"
        )));
    }

    /// A document reopened (or opened) after `didSave` added an exclusion during the help
    /// wait was opened under that exclusion, so it remains client-named after `open_workspace`.
    #[test]
    fn a_document_opened_after_did_save_exclusion_during_the_wait_is_named_by_the_client() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        state.pending_help_workspace_root = Some(dir.path().to_path_buf());

        let config_path = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&config_path, "[source]\nexclude = [\"copy\"]\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&config_path).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );

        assert!(state.client_named_excluded.contains(&uri));
        let file_id = state.vfs_file_for_url(&uri).expect("reopened excluded doc stays in VFS");
        assert!(state.vfs.read().exists(file_id));
    }

    /// Even when an existing `PauseGate` still caches a negative answer within its TTL
    /// and the project uses `.bsl-analyzer.json` (no TOML), `open_workspace` checks the
    /// signal freshly and defers without waiting out the pause.
    #[test]
    fn a_fresh_pause_with_a_stale_cached_gate_defers_open_without_waiting() {
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::write(dir.path().join("Module.bsl"), MODULE).unwrap();
        std::fs::write(dir.path().join(".bsl-analyzer.json"), "{}").unwrap();
        let pause_file = stdx::read_gate::signal_path(dir.path());
        std::fs::create_dir_all(pause_file.parent().unwrap()).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();

        let gate = stdx::read_gate::register_gate(stdx::read_gate::PauseGate::with_ttl(
            dir.path(),
            Duration::from_secs(5),
        ));
        assert!(gate.deadline_fresh().is_none());
        let end = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 10;
        std::fs::write(&pause_file, end.to_string()).unwrap();

        let started = Instant::now();
        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(started.elapsed() < Duration::from_secs(2), "open_workspace waited out the pause");
        assert!(state.pending_paused_workspace_open.is_some());
        assert!(state.project.is_none());
        assert!(!state.project_rejected);
    }

    /// Adding and then removing an exclusion via two `didSave` events during the help
    /// wait must restore the still-open buffer into `open_files` and VFS.
    #[test]
    fn lifting_a_temporary_exclusion_during_the_wait_readmits_the_open_buffer() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        init_pending_workspace(&mut state, dir.path(), None);
        let id = crate::lsp::file_id(&state, &uri).unwrap();

        let config_path = dir.path().join("bsl-analyzer.toml");
        let config_uri = Url::from_file_path(&config_path).unwrap();
        std::fs::write(&config_path, "[source]\nexclude = [\"copy\"]\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: config_uri.clone() },
                text: None,
            },
        )
        .unwrap();
        assert!(!state.open_files.contains(&id));

        std::fs::write(&config_path, "[source]\nexclude = []\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: config_uri },
                text: None,
            },
        )
        .unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.open_files.contains(&id));
        assert!(state.vfs.read().exists(id));
    }

    /// A `didSave` adding an exclusion while a source pause is active still governs a
    /// subsequent `didOpen` after the pause lifts before `open_workspace`.
    #[test]
    fn paused_did_save_exclusion_still_governs_subsequent_did_open() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        init_pending_workspace(&mut state, dir.path(), None);

        let config_path = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&config_path, "[source]\nexclude = [\"copy\"]\n").unwrap();
        stdx::read_gate::register(dir.path());
        stdx::read_gate::pause(dir.path(), std::time::Duration::from_secs(30)).unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&config_path).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();
        stdx::read_gate::resume(dir.path()).unwrap();

        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.client_named_excluded.contains(&uri));
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.vfs.read().exists(file_id));
    }

    /// A pause published mid-read inside `Project::new` (after the pre-check, right
    /// before `wait_until_open`) must be refused immediately without sleeping.
    #[test]
    fn pause_appearing_inside_wait_until_open_is_refused_without_sleeping() {
        use std::time::{Duration, Instant};

        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::write(dir.path().join("Module.bsl"), MODULE).unwrap();
        std::fs::write(dir.path().join(".bsl-analyzer.json"), "{}").unwrap();
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();

        let root = dir.path().to_path_buf();
        let once = std::cell::Cell::new(false);
        let _hook = stdx::read_gate::with_thread_cancel(move || {
            if !once.replace(true) {
                stdx::read_gate::pause(&root, Duration::from_secs(5)).unwrap();
            }
            false
        });
        let started = Instant::now();
        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        let elapsed = started.elapsed();
        stdx::read_gate::resume(dir.path()).unwrap();
        assert!(elapsed < Duration::from_secs(2), "refused pause slept for {elapsed:?}");
        assert!(state.pending_paused_workspace_open.is_some());
        assert!(state.project.is_none());
    }

    /// Saving a parent config reached via a symlinked `extends` path during the help
    /// wait matches `config_extends_paths` using canonicalized directory spelling.
    #[cfg(unix)]
    #[test]
    fn symlinked_extends_did_save_during_the_wait_refreshes_exclusions() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        std::fs::create_dir(dir.path().join("shared")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("shared"), dir.path().join("alias")).unwrap();
        let base_config = dir.path().join("shared").join("base.toml");
        std::fs::write(&base_config, "").unwrap();
        std::fs::write(dir.path().join("bsl-analyzer.toml"), "extends = \"alias/base.toml\"\n")
            .unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        let startup_cfg = ProjectConfig::load(dir.path()).unwrap();
        init_pending_workspace(&mut state, dir.path(), startup_cfg.as_ref());

        let alias_config = dir.path().join("alias").join("base.toml");
        std::fs::write(&alias_config, "[source]\nexclude = [\"copy\"]\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&alias_config).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.client_named_excluded.contains(&uri));
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.vfs.read().exists(file_id));
    }

    /// Repeated `didSave` events while paused must not erase the fact that a tab was
    /// opened after the first paused save, and flushing on `didOpen` of a new unsaved
    /// buffer must not mark that buffer as existing on disk.
    #[test]
    fn repeated_paused_did_save_keeps_tab_and_flush_preserves_unsaved_draft() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        init_pending_workspace(&mut state, dir.path(), None);

        let config_path = dir.path().join("bsl-analyzer.toml");
        let config_uri = Url::from_file_path(&config_path).unwrap();
        std::fs::write(&config_path, "[source]\nexclude = [\"copy\"]\n").unwrap();
        stdx::read_gate::register(dir.path());
        stdx::read_gate::pause(dir.path(), std::time::Duration::from_secs(30)).unwrap();

        let save_config = |state: &mut GlobalState| {
            crate::handlers::handle_did_save(
                state,
                lsp_types::DidSaveTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: config_uri.clone() },
                    text: None,
                },
            )
            .unwrap();
        };
        save_config(&mut state);
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();
        save_config(&mut state);
        stdx::read_gate::resume(dir.path()).unwrap();

        // Opening an unsaved file flushes the deferred config reload without treating
        // the new buffer itself as already existing on disk.
        let draft_path = dir.path().join("Draft.bsl");
        let draft_uri = Url::from_file_path(&draft_path).unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(
                    draft_uri.clone(),
                    "bsl".into(),
                    1,
                    "// draft".into(),
                ),
            },
        )
        .unwrap();
        let draft_id = state.vfs_file_for_url(&draft_uri).unwrap();
        assert!(!state.open_disk_existing.contains(&draft_id));
        stdx::read_gate::pause(dir.path(), std::time::Duration::from_secs(30)).unwrap();
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri: draft_uri } },
        )
        .unwrap();
        assert!(
            state.pending_closed_rekeys.iter().any(|(id, _, keep)| *id == draft_id && *keep),
            "unsaved buffer closed under pause must keep preserve_on_missing=true"
        );
        stdx::read_gate::resume(dir.path()).unwrap();

        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.client_named_excluded.contains(&uri));
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.vfs.read().exists(file_id));
    }

    /// A pause active only during startup `extends` discovery (before any `didSave`) must
    /// not promote a document opened before the first exclusion-adding `didSave`.
    #[test]
    fn paused_startup_extends_does_not_promote_tab_opened_before_first_exclusion_save() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let config_path = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&config_path, "[source]\nexclude = []\n").unwrap();
        let startup_cfg = ProjectConfig::load(dir.path()).unwrap();

        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        stdx::read_gate::register(dir.path());
        stdx::read_gate::pause(dir.path(), std::time::Duration::from_secs(30)).unwrap();
        init_pending_workspace(&mut state, dir.path(), startup_cfg.as_ref());

        // Document opened while only startup extends discovery was paused, before any save.
        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();
        let file_id = state.vfs_file_for_url(&uri).unwrap();

        // First config save adding `exclude = ["copy"]` lands under the pause.
        std::fs::write(&config_path, "[source]\nexclude = [\"copy\"]\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&config_path).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();

        stdx::read_gate::resume(dir.path()).unwrap();
        flush_paused_workspace_open(&mut state);

        assert!(!state.client_named_excluded.contains(&uri));
        assert!(!state.vfs.read().exists(file_id));
    }

    /// Saving an unrelated `.toml` file under a pause must not mark pending config
    /// refresh, whereas saving a non-`.toml` `extends` parent (e.g. `team.cfg`) tracked
    /// from `ProjectConfig::extends_chain` must be recognized even under a pause.
    #[test]
    fn paused_extends_uses_loaded_chain_not_file_extension() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let _resume = ResumeOnDrop(dir.path().to_path_buf());
        std::fs::create_dir(dir.path().join("copy")).unwrap();
        let module = dir.path().join("copy").join("Module.bsl");
        std::fs::write(&module, MODULE).unwrap();
        let parent_cfg = dir.path().join("team.cfg");
        std::fs::write(&parent_cfg, "[source]\nexclude = []\n").unwrap();
        let config_path = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&config_path, "extends = \"team.cfg\"\n").unwrap();
        let unrelated_toml = dir.path().join("notes.toml");
        std::fs::write(&unrelated_toml, "key = 1\n").unwrap();
        let startup_cfg = ProjectConfig::load(dir.path()).unwrap();

        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        stdx::read_gate::register(dir.path());
        stdx::read_gate::pause(dir.path(), std::time::Duration::from_secs(30)).unwrap();
        init_pending_workspace(&mut state, dir.path(), startup_cfg.as_ref());

        // Saving an unrelated .toml under pause must not arm pending_paused_exclusions_refresh.
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&unrelated_toml).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();
        assert!(!state.pending_paused_exclusions_refresh);

        // Saving the actual `extends = "team.cfg"` parent under pause DOES arm refresh,
        // so opening `copy/Module.bsl` afterwards keeps it client-named.
        std::fs::write(&parent_cfg, "[source]\nexclude = [\"copy\"]\n").unwrap();
        crate::handlers::handle_did_save(
            &mut state,
            lsp_types::DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(&parent_cfg).unwrap(),
                },
                text: None,
            },
        )
        .unwrap();
        assert!(state.pending_paused_exclusions_refresh);

        crate::handlers::handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        crate::handlers::handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "bsl".into(), 2, MODULE.into()),
            },
        )
        .unwrap();
        stdx::read_gate::resume(dir.path()).unwrap();
        open_workspace(
            &mut state,
            Some(dir.path().to_path_buf()),
            Some(project_model::ExcludedPaths::default()),
        );
        assert!(state.client_named_excluded.contains(&uri));
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.vfs.read().exists(file_id));
    }
}
