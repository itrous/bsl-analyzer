use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use base_db::SourceDatabase;
use lsp_types::{
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem, Url,
    VersionedTextDocumentIdentifier,
};

use super::*;

fn module(root: &Path, directory: &str, body: &str) -> PathBuf {
    let dir = root.join(directory);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Configuration.xml"),
        r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#).unwrap();
    let module = dir.join("Module.bsl");
    fs::write(&module, body).unwrap();
    module
}

fn open(state: &mut GlobalState, path: &Path, text: &str) -> Url {
    let uri = Url::from_file_path(path).unwrap();
    crate::handlers::handle_did_open(
        state,
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "bsl".into(),
                version: 1,
                text: text.into(),
            },
        },
    )
    .unwrap();
    uri
}

fn close(state: &mut GlobalState, uri: Url) {
    crate::handlers::handle_did_close(
        state,
        DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri } },
    )
    .unwrap();
}

fn wait_for_seed(state: &mut GlobalState) {
    let deadline = Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    while !state.vfs_done {
        assert!(
            Instant::now() < deadline,
            "editor seed timed out: {:?}",
            state.analysis_host.owner().unwrap().readiness()
        );
        refresh_shared_readiness(state);
        state.schedule_shared_seed();
        if let Ok(task) = state.task_pool.receiver.recv_timeout(Duration::from_millis(20)) {
            handle_task(state, task).unwrap();
        }
    }
}

/// Wait until the session may read its disk. A late watcher event closes the disk again after
/// any publication: an open, edit, or close that meets it is deferred, and the read that succeeds
/// here replays it. Any refusal but "retry" is a failure.
fn wait_for_disk(state: &mut GlobalState) {
    let deadline = Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    while let Err(error) = state.prepare_disk_read() {
        assert!(
            error.is::<ide_host_core::WorkspaceDiskBusy>()
                || error.to_string() == mcp_server::worktree::LOADING,
            "{error:#}"
        );
        assert!(Instant::now() < deadline, "the session disk stayed closed: {error:#}");
        if let Ok(task) = state.task_pool.receiver.recv_timeout(Duration::from_millis(20)) {
            handle_task(state, task).unwrap();
        }
    }
}

#[test]
fn worktree_editor_reads_its_saved_disk_and_only_its_own_open_buffers() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    module(root, "base", "Procedure Shared()\nEndProcedure");
    let old = module(root, "original", "Procedure Original()\nEndProcedure");
    let saved = "Procedure Replacement()\nEndProcedure";
    let local = module(root, "replacement", saved);
    fs::write(
        root.join("bsl-analyzer.toml"),
        r#"
[source]
root = "base"
extensions = [{ name="Extra", path="original" }]
"#,
    )
    .unwrap();
    let project = project_model::Project::new(root).unwrap();
    let replacement =
        project.with_worktree_extensions(&[("Extra".into(), "replacement".into())]).unwrap();
    let cache_dir = stdx::test_temp::tempdir().unwrap();
    let cache =
        mcp_server::WorkspaceCacheLayout::for_project(&project, Some(cache_dir.path()), root, None)
            .unwrap();
    let backend = mcp_server::SharedState::shared_workspace_with_cache_and_prefixes(
        root.into(),
        cache.clone(),
        None,
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let pool = mcp_server::worktree::Pool::default();
    let ticket = pool.admit(replacement, cache, None).unwrap().unwrap();
    let owner = backend.worktree_handle(ticket);
    let (sender, receiver) = crossbeam_channel::unbounded();
    let mut state = GlobalState::new_shared(sender, owner.clone());
    state.init_empty_source_root();
    state.workspace_root = Some(root.into());
    let mcp_server::WorkspaceRead::Ready(project) = owner.project() else {
        panic!("missing bootstrap project");
    };
    apply_shared_project(&mut state, root.into(), project);
    let buffer = "Procedure Buffer()\nEndProcedure";
    let uri = open(&mut state, &local, buffer);
    wait_for_seed(&mut state);
    let id = state.open_file_uri_ids[&uri];
    assert_eq!(&*state.analysis_host.raw_database().file_text(id), buffer);
    let before_edit = state.mem_docs.freeze();
    let edited = "Procedure Edited()\nEndProcedure";
    crate::handlers::handle_did_change(
        &mut state,
        DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: edited.into(),
            }],
        },
    )
    .unwrap();
    wait_for_disk(&mut state);
    assert_eq!(&*state.analysis_host.raw_database().file_text(id), edited);
    let mcp_server::WorkspaceRead::Ready(disk) = owner.request_analysis() else {
        panic!("missing saved view");
    };
    assert_eq!(&*disk.file_text(id), saved);
    drop(disk);

    let updated = "Procedure SavedExternally()\nEndProcedure";
    fs::write(&local, updated).unwrap();
    assert!(owner.notify_changed_path(&local));
    let deadline = Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    loop {
        assert!(Instant::now() < deadline, "saved change timed out: {:?}", owner.readiness());
        if let mcp_server::WorkspaceRead::Ready(snapshot) = owner.snapshot() {
            let expected = ide_host_core::DiskFileState::Readable {
                revision: base_db::content_revision(updated),
            };
            if snapshot.files.iter().any(|file| file.file_id == id && file.state == expected) {
                break;
            }
        }
        if let Ok(task) = state.task_pool.receiver.recv_timeout(Duration::from_millis(20)) {
            handle_task(&mut state, task).unwrap();
        }
    }
    wait_for_disk(&mut state);
    assert_eq!(&*state.analysis_host.raw_database().file_text(id), edited);
    assert_eq!(before_edit.get(&uri).unwrap().text(), buffer);
    drop(before_edit);
    let original_uri = Url::from_file_path(&old).unwrap();
    assert!(state.vfs_file_for_url(&original_uri).is_err());
    let detached = open(&mut state, &old, "Procedure Detached()\nEndProcedure");
    wait_for_disk(&mut state);
    let detached_id = state.open_file_uri_ids[&detached];
    let db = state.analysis_host.raw_database();
    assert!(db.source_root_input(base_db::BSL_SOURCE_ROOT).root(db).is_detached(detached_id));
    close(&mut state, detached);
    assert!(state.vfs_file_for_url(&original_uri).is_err());
    close(&mut state, uri);
    wait_for_disk(&mut state);
    wait_for_seed(&mut state);
    assert_eq!(&*state.analysis_host.raw_database().file_text(id), updated);
    let request_id = lsp_server::RequestId::from(375);
    let deadline = Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    let response = loop {
        let req = Request::new(
            request_id.clone(),
            "bsl/metadataRenamePreview".into(),
            serde_json::Value::Null,
        );
        handle_lsp_msg(&mut state, Message::Request(req)).unwrap();
        let response = receiver
            .try_iter()
            .find_map(|message| match message {
                Message::Response(response) if response.id == request_id => Some(response),
                _ => None,
            })
            .expect("missing response for metadataRenamePreview");
        if response
            .error
            .as_ref()
            .is_some_and(|error| error.message == mcp_server::worktree::LOADING)
        {
            assert!(Instant::now() < deadline, "worktree stayed loading on metadataRenamePreview");
            wait_for_disk(&mut state);
            continue;
        }
        break response;
    };
    assert!(response
        .error
        .as_ref()
        .is_some_and(|error| error.message.contains("exclusive ownership")));
    let failure = owner.reserve_editor(usize::MAX).err().expect("must exceed the session pool");
    assert_eq!(failure.kind(), std::io::ErrorKind::OutOfMemory);
    refresh_shared_readiness(&mut state);
    assert!(state.shutdown_requested);
    assert!(receiver.try_iter().any(|message| matches!(message, Message::Notification(note)
        if note.method == "window/showMessage" && note.params["message"].as_str().is_some_and(|s| s.contains("retry after another session closes")))));
    assert!(matches!(
        backend.workspace_handle().readiness(),
        mcp_server::WorkspaceReadiness::Ready { .. }
    ));
}
