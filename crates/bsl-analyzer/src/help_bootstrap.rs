//! Platform help selection for every command that analyzes or serves platform
//! docs. It runs before the first platform lookup, so the configured source —
//! not the build default — serves the whole process. The LSP server answers its
//! client while the help loads and opens the workspace once it is in place.

use std::path::{Path, PathBuf};

use project_model::ProjectConfig;

use crate::global_state::{GlobalState, Task};
use crate::lsp::Progress;

/// Names the progress token; the workspace load reports under a token of its own.
const PROGRESS_TITLE: &str = "Platform help";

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

/// Selects the platform help from an already loaded project config.
pub fn bootstrap_for_config(config: &ProjectConfig, root: &Path) {
    platform_help::bootstrap(Some(config), root);
}

/// Loads the platform help of the workspace on a thread of its own, so that unpacking
/// it holds back neither the answer to `initialize` nor the requests that need no help.
/// Until [`open_workspace`] runs, the session serves as one whose workspace is loading.
pub(crate) fn load_beside_the_event_loop(
    state: &GlobalState,
    config: Option<ProjectConfig>,
    workspace_root: Option<PathBuf>,
) {
    state.report_progress(
        PROGRESS_TITLE,
        Progress::Begin,
        Some("Loading platform help...".into()),
        None,
    );
    let help_root =
        workspace_root.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    // Only the task channel goes to the thread: a clone of the client's channel would
    // keep a session that ends meanwhile from closing its output.
    let tasks = state.task_pool.pool.sender.clone();
    platform_help::bootstrap_in_background(config, help_root, move || {
        let _ = tasks.send(Task::PlatformHelpLoaded { workspace_root });
    });
}

/// Starts loading the workspace once the platform help is in place: reading a project
/// and its metadata looks the platform up.
pub(crate) fn open_workspace(state: &mut GlobalState, workspace_root: Option<PathBuf>) {
    state.report_progress(PROGRESS_TITLE, Progress::End, None, None);
    let Some(root) = workspace_root else {
        tracing::warn!("No workspace root provided by client");
        state.update_diagnostics_config();
        // Without a workspace root no VFS loader runs, so no `Finished` event
        // will ever flip this flag — mark the (empty) workspace as loaded or
        // diagnostics would stay deferred forever.
        state.vfs_done = true;
        crate::server::replay_documents_opened_during_the_load(state);
        return;
    };
    if let Err(e) = state.set_workspace_root(root) {
        state.show_error_message(format!(
            "bsl-analyzer: invalid project, analysis unavailable: {e}"
        ));
        // Keep the readiness gate closed: this workspace was rejected, so no
        // loader completion can establish a valid analysis substrate.
        state.update_diagnostics_config();
        return;
    }
    crate::handlers::notification::name_documents_opened_before_the_first_project(state);
    state.sync_detached_sources();
}

#[cfg(test)]
mod tests {
    use lsp_types::{DidOpenTextDocumentParams, TextDocumentItem, Url};

    use super::open_workspace;
    use crate::global_state::{GlobalState, Task};

    const MODULE: &str = "Процедура Тест()\nКонецПроцедуры\n";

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

        open_workspace(&mut state, None);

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
        let uri = Url::from_file_path(&module).unwrap();
        let (mut state, _receiver) = waiting_session(&uri);
        assert!(state.client_named_excluded.is_empty(), "the project is not known yet");

        open_workspace(&mut state, Some(dir.path().to_path_buf()));

        assert!(state.project.is_some());
        assert!(state.client_named_excluded.contains(&uri));
    }
}
