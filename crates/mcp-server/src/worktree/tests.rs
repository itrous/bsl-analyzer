use std::{fs, time::Duration};

use super::*;
use crate::{WorkspaceCacheLayout, WorkspaceRead, WorkspaceReadiness};

fn wait(mut predicate: impl FnMut() -> bool) {
    let bound = test_utils::wait::hang_guard(Duration::from_secs(30));
    let limit = std::time::Instant::now() + bound;
    while !predicate() {
        assert!(std::time::Instant::now() < limit, "worktree worker made no progress");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The index the session serves. A background reconcile may republish it at any moment, and until
/// it does the read is refused with [`LOADING`]: only that refusal is waited out.
fn published_index(session: &SharedState) -> Arc<SessionIndex> {
    let mut index = None;
    wait(|| {
        index = match session.worktree_index() {
            Ok(index) => Some(index.expect("a worktree session")),
            Err(error) if error == LOADING => None,
            Err(error) => panic!("the worktree index is gone: {error}"),
        };
        index.is_some()
    });
    index.unwrap()
}

/// The workspace snapshot the session serves. A background reconcile temporarily sets
/// `DiagnosticsStatus::Loading` while rebuilding the resident, so only `Loading` is waited out.
fn published_snapshot(session: &SharedState) -> ide_host_core::WorkspaceSnapshot {
    let mut snapshot = None;
    wait(|| {
        snapshot = match session.diagnostics().workspace_snapshot() {
            Ok(ready) => Some(ready),
            Err(crate::diagnostics_state::DiagnosticsStatus::Loading) => None,
            Err(status) => panic!("the worktree snapshot is gone: {status:?}"),
        };
        snapshot.is_some()
    });
    snapshot.unwrap()
}

fn ready(handle: &WorkspaceHandle) -> bool {
    match handle.readiness() {
        WorkspaceReadiness::Ready { .. } => handle.validate_worktree_read().is_ok(),
        WorkspaceReadiness::Loading => false,
        other => panic!("worker failed to seed: {other:?}"),
    }
}

#[test]
fn worktree_close_cancels_waiters_and_growth_failure_keeps_the_neighbor_live() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["main", "original", "many", "small"] {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("Configuration.xml"),
            r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#).unwrap();
        fs::write(path.join("Module.bsl"), "Procedure P()\nEndProcedure").unwrap();
    }
    fs::write(
        root.join("bsl-analyzer.toml"),
        "[source]\nroot='main'\nextensions=[{name='Extra',path='original'}]\n",
    )
    .unwrap();
    let project = project_model::Project::new(&root).unwrap();
    let cache_dir = stdx::test_temp::tempdir().unwrap();
    let cache =
        WorkspaceCacheLayout::for_project(&project, Some(cache_dir.path()), &root, None).unwrap();
    let state = SharedState::shared_workspace_with_cache_and_prefixes(
        root.clone(),
        cache.clone(),
        None,
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let base = state.workspace_handle();
    wait(|| ready(&base));
    let limit = 5 * pool::INITIAL;
    let pool = Pool::new(limit, 1, Duration::from_secs(1));
    let admission = |name: &str| {
        let view = project.with_worktree_extensions(&[("Extra".into(), name.into())]).unwrap();
        pool.admit(view, cache.clone(), None)
    };
    let connect = |name: &str| state.worktree_handle(admission(name).unwrap().unwrap());
    // A canonical alias shares the disk but has to retain its own pins.
    let alias = connect("original");
    assert!(!alias.is_worktree() && ready(&alias));
    assert_eq!(pool.used(), pool::INITIAL);
    let reserved = pool.reserve(limit - pool.used()).unwrap();
    assert!(matches!(
        admission("original"),
        Err(crate::broker::transport::AdmissionFailure::Capacity)
    ));
    drop((alias, reserved));
    assert_eq!(pool.used(), 0);
    let busy = pool.acquire(|| false).unwrap();
    let abandoned = connect("small");
    assert_eq!(pool.used(), pool::INITIAL);
    drop(abandoned);
    wait(|| pool.used() == 0);
    drop(busy);
    let neighbor = connect("small");
    wait(|| ready(&neighbor));
    // Hold a reader until preparation has taken the old owner's snapshot.
    // Publishing the base edit at that barrier must force a fresh seed.
    let gate = neighbor.disk_gate();
    let reader = gate.try_read().unwrap();
    let local = root.join("small/Module.bsl");
    let shared = root.join("main/Module.bsl");
    let updated = "Procedure Updated()\nEndProcedure";
    fs::write(&local, updated).unwrap();
    assert!(neighbor.notify_changed_path(&local));
    wait(|| gate.is_frozen());
    assert!(neighbor.validate_worktree_read().is_err());
    fs::write(&shared, updated).unwrap();
    let revision = base_db::content_revision(updated);
    let contains = |snapshot: &ide_host_core::WorkspaceSnapshot, path: &Path| {
        snapshot.files.iter().any(|f| {
            f.path == path && f.state == ide_host_core::DiskFileState::Readable { revision }
        })
    };
    wait(
        || matches!(base.refresh_saved_path(&shared), WorkspaceRead::Ready(ref snap) if contains(snap,&shared)),
    );
    drop(reader);
    wait(|| {
        ready(&neighbor)
            && matches!(neighbor.snapshot(), WorkspaceRead::Ready(ref snap)
        if contains(snap,&shared) && contains(snap,&local))
    });
    let small_usage = pool.used();
    for i in 0..1025 {
        fs::write(root.join(format!("many/mod{i}.bsl")), "").unwrap();
    }
    let many = connect("many");
    wait(|| ready(&many));
    let WorkspaceRead::Ready(snapshot) = many.snapshot() else { panic!("no snapshot") };
    assert!(
        snapshot.files.iter().filter(|f| f.path.starts_with(root.join("many"))).count() >= 1025
    );
    drop(snapshot);
    let rest = limit - pool.used();
    let full = pool.reserve(rest).unwrap();
    assert!(matches!(
        admission("small"),
        Err(crate::broker::transport::AdmissionFailure::Capacity)
    ));
    let file = root.join("many/new.bsl");
    fs::write(&file, "Procedure Another()\nEndProcedure").unwrap();
    assert!(many.notify_changed_path(&file));
    wait(|| matches!(many.readiness(), WorkspaceReadiness::Failed(ref e) if e == pool::EXHAUSTED));
    assert!(matches!(many.snapshot(), WorkspaceRead::Failed(_)));
    wait(|| pool.used() == small_usage + rest);
    assert!(many.catalog().files().is_empty(), "retired view kept its interner");
    assert!(ready(&base) && ready(&neighbor));
    drop(full);
    let next = connect("small");
    wait(|| ready(&next));
    assert_eq!(next.catalog().file_id(&file), None);
    drop((next, many, neighbor));
    wait(|| pool.used() == 0);
    assert!(ready(&base));
    drop(base);
    state.shutdown();
}

#[test]
fn worktree_notification_overflow_becomes_one_reconciliation() {
    let mut pending = Pending::default();
    for _ in 0..1100 {
        pending.push(PathBuf::from("a".repeat(1024)));
    }
    assert!(pending.full && pending.paths.is_empty());
    pending.push("later".into());
    assert!(pending.paths.is_empty());
}

#[test]
fn worktree_busy_engine_reopens_only_proven_base_rows_and_keeps_session_hits() {
    use bsl_search::{Chunker, Store};
    use tokio_util::sync::CancellationToken;

    let dir = stdx::test_temp::tempdir().unwrap();
    let cache_dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let common = "Procedure MainOnly() Export\nEndProcedure\n";
    let stale = "Procedure Outdated() Export\nEndProcedure\n";
    let same = "Procedure BothCopies() Export\nEndProcedure\n";
    let hidden = "Procedure HiddenBase() Export\nEndProcedure\n";
    let saved = "Procedure SavedWorktree() Export\nEndProcedure\n";
    for folder in ["main", "base-ext", "changed-ext"] {
        let path = root.join(folder);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("Configuration.xml"), "<Configuration/>").unwrap();
    }
    fs::write(
        root.join("bsl-analyzer.toml"),
        "[source]\nroot='main'\nextensions=[{name='Extra',path='base-ext'}]\n",
    )
    .unwrap();
    for (name, text) in [
        ("main/Module.bsl", common),
        ("main/Stale.bsl", common),
        ("base-ext/Module.bsl", hidden),
        ("changed-ext/Module.bsl", saved),
        ("base-ext/Same.bsl", same),
        ("changed-ext/Same.bsl", same),
    ] {
        fs::write(root.join(name), text).unwrap();
    }
    let project = project_model::Project::new(&root).unwrap();
    let cache =
        WorkspaceCacheLayout::for_project(&project, Some(cache_dir.path()), &root, None).unwrap();
    let state = SharedState::shared_workspace_with_cache_and_prefixes(
        root.clone(),
        cache.clone(),
        None,
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let base = state.workspace_handle();
    wait(|| ready(&base));
    let pool = Pool::new(8 * pool::INITIAL, 1, Duration::MAX);
    let permit = pool.acquire(|| false).unwrap();
    let mut config = crate::SessionConfig::default();
    let view = project.with_worktree_extensions(&[("Extra".into(), "changed-ext".into())]).unwrap();
    config.set_worktree(pool.admit(view, cache.clone(), None).unwrap());
    let session = state.for_session(config);
    // Pause before the first publication. A semantic answer may race from
    // "loading" through several disk snapshots during that same tool call.
    let begin = |tool: &'static str| {
        let request = rmcp::model::CallToolRequestParams::new(tool).with_arguments(
            serde_json::from_value(serde_json::json!({"action":"validate"})).unwrap(),
        );
        request_view(&session, &request).unwrap().unwrap()
    };
    let cold = [begin("metadata"), begin("diagnostics"), begin("query")];
    let outline = begin("outline");
    drop(permit);
    wait(|| matches!(session.worktree_index(), Ok(Some(_))));
    let response = || Ok(rmcp::model::CallToolResult::success(Vec::new()).into());
    for request in cold {
        assert_eq!(request.finish(response()).unwrap_err().data.unwrap()["code"], LOADING);
    }
    outline.finish(response()).unwrap();
    {
        let mut index = None;
        wait(|| match session.worktree_index() {
            Ok(live) => {
                index = live;
                index.is_some()
            }
            Err(error) => {
                assert_eq!(error, LOADING);
                false
            }
        });
        let index = index.unwrap();
        assert_eq!(index.files.modules.len(), 1);
        let mut store = Store::open(&cache.search_db_path()).unwrap();
        for (path, text) in [
            ("main/Module.bsl", common),
            ("main/Stale.bsl", stale),
            ("base-ext/Module.bsl", hidden),
            ("base-ext/Same.bsl", same),
        ] {
            let key = index.files.shared.key_of_path(&root.join(path)).unwrap();
            store
                .reindex_file(
                    &key.root_id,
                    &key.path,
                    blake3::hash(text.as_bytes()).as_bytes(),
                    &Chunker::chunk(text),
                    None,
                )
                .unwrap();
        }
        let _busy = state.search_engine().lock().unwrap();
        let cancel = CancellationToken::new();
        // The base owner may still be checking for drift, and a contended resident refuses a read
        // with "retry". Repeat only that refusal, and only against this same publication.
        let search = |query: &str| {
            let mut answer = None;
            wait(|| {
                match crate::tools::search::worktree_code(&session, &index, &cancel, query, 1) {
                    Ok(found) => answer = Some(found.structured_content.unwrap()),
                    Err(failure) => {
                        let error = failure.expect_error();
                        assert_eq!(error.message, LOADING, "{error:?}");
                        if let Ok(Some(live)) = session.worktree_index() {
                            assert!(Arc::ptr_eq(&index, &live), "the publication was replaced");
                        }
                    }
                }
                answer.is_some()
            });
            answer.unwrap()
        };
        for (name, origin) in
            [("MainOnly", "shared"), ("BothCopies", "shared"), ("SavedWorktree", "session")]
        {
            let hit = search(name);
            assert_eq!(hit["hits"][0]["origin"], origin, "{hit}");
            assert_eq!(hit["hits"][0]["symbol"], name, "{hit}");
            if name == "BothCopies" {
                assert_eq!(hit["hits"][0]["root_id"], "changed-ext");
            }
        }
        for name in ["HiddenBase", "Outdated"] {
            let response = search(name);
            assert_eq!(response["shown"], 0, "{response}");
            assert_eq!(response["coverage"]["status"], "partial", "{response}");
        }
        assert!(store.text_search("SavedWorktree", 5, Some("code")).unwrap().is_empty());
        cancel.cancel();
        assert!(
            crate::tools::search::worktree_code(&session, &index, &cancel, "MainOnly", 1).is_err()
        );
    }
    drop(session);
    wait(|| pool.used() == 0);
    drop(base);
    state.shutdown();
}

/// A real disk owner and one private MCP view for publication and release races.
fn with_saved_module(
    provider: Option<&str>,
    check: impl FnOnce(&SharedState, SharedState, &Pool, &Path),
) {
    with_saved_module_budget(provider, provider.map(|_| (1, 65536)), check);
}

fn with_saved_module_budget(
    provider: Option<&str>,
    budget: Option<(u64, u64)>,
    check: impl FnOnce(&SharedState, SharedState, &Pool, &Path),
) {
    let dir = stdx::test_temp::tempdir().unwrap();
    let cache_dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for folder in ["main", "original", "replacement"] {
        let path = root.join(folder);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("Configuration.xml"), "<Configuration/>").unwrap();
        fs::write(path.join("Module.bsl"), format!("Procedure {folder}()\nEndProcedure\n"))
            .unwrap();
    }
    fs::write(
        root.join("bsl-analyzer.toml"),
        "[source]\nroot='main'\nextensions=[{name='Extra',path='original'}]\n",
    )
    .unwrap();
    let project = project_model::Project::new(&root).unwrap();
    let cache =
        WorkspaceCacheLayout::for_project(&project, Some(cache_dir.path()), &root, None).unwrap();
    let owner = SharedState::shared_workspace_with_cache_and_prefixes(
        root.clone(),
        cache.clone(),
        None,
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let base = owner.workspace_handle();
    wait(|| ready(&base));
    let ttl = if provider.is_some() { Duration::from_secs(60) } else { Duration::from_secs(3) };
    let pool = Pool::new(6 * pool::INITIAL, 2, ttl);
    if let Some(url) = provider {
        let config = crate::state::test_support::mock_semantic_config(url);
        let db = cache_dir.path().join("mock-search.db");
        *owner.search_engine().lock().unwrap() =
            Some(bsl_search::SearchEngine::new(&db, config).unwrap());
    }
    let mut config = crate::SessionConfig::default();
    let view = project.with_worktree_extensions(&[("Extra".into(), "replacement".into())]).unwrap();
    config.set_worktree(pool.admit(view, cache, budget).unwrap());
    let session = owner.for_session(config);
    wait(|| matches!(session.worktree_index(), Ok(Some(_))));
    check(&owner, session, &pool, &root.join("replacement/Module.bsl"));
    wait(|| pool.used() == 0);
    drop(base);
    owner.shutdown();
}

#[test]
fn diagnostics_findings_use_the_session_graph_method_id() {
    with_saved_module(None, |_, session, _, path| {
        let index = published_index(&session);
        let key = index.files.roots.key_of_path(path).unwrap();
        let expected = index.graph.method_id(&key, "replacement").unwrap().to_owned();
        let mut findings = vec![serde_json::json!({
            "graph_id": "method/file/Module.bsl::replacement",
            "location": {"root_id": key.root_id, "path": key.path},
        })];
        index.graph.project_findings(&mut findings, &index.files, None);
        assert_eq!(findings[0]["graph_id"], expected);
        assert_ne!(findings[0]["graph_id"], "method/file/Module.bsl::replacement");
    });
}

#[test]
fn stable_unreadable_refresh_keeps_the_snapshot_ready() {
    with_saved_module(None, |_, session, _, path| {
        let view = session.diagnostics().worktree.as_ref().unwrap();
        fs::write(path, [0xff]).unwrap();
        view.notify(path);
        wait(
            || matches!(session.worktree_index(), Ok(Some(ref live)) if live.files.unread_files() == 1),
        );
        assert!(matches!(view.refresh(path), WorkspaceRead::Ready(_)));
    });
}

#[test]
fn content_free_rescan_keeps_the_published_index() {
    with_saved_module(None, |_, session, _, _| {
        let view = session.diagnostics().worktree.as_ref().unwrap();
        let index = published_index(&session);
        let sequence = lock_recover(&view.control.published).sequence;
        view.rescan();
        wait(|| lock_recover(&view.control.published).sequence > sequence);
        let current = published_index(&session);
        assert!(Arc::ptr_eq(&index, &current), "a content-free rescan rebuilt the session index");
    });
}

#[test]
fn unreadable_request_retry_keeps_an_unchanged_publication() {
    with_saved_module(None, |_, session, pool, path| {
        let view = session.diagnostics().worktree.as_ref().unwrap();
        // Writes through a link in an unwatched directory raise no event: otherwise the
        // watcher may start its own rebuild before the retry looks at the file.
        let unwatched = stdx::test_temp::tempdir().unwrap();
        let link = unwatched.path().join("Module.bsl");
        fs::hard_link(path, &link).unwrap();
        fs::write(&link, [0xff]).unwrap();
        view.notify(path);
        wait(
            || matches!(session.worktree_index(), Ok(Some(ref live)) if live.files.unread_files() == 1),
        );
        let (sequence, index) = {
            let published = lock_recover(&view.control.published);
            (published.sequence, published.index.clone())
        };
        assert!(!view.retry_unread(path));
        let published = lock_recover(&view.control.published);
        assert_eq!(published.sequence, sequence);
        assert!(published
            .index
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, index.as_ref().unwrap())));
        drop(published);
        // Hold publication permits so periodic reconcile cannot publish before retry_unread runs.
        let busy = [pool.acquire(|| false).unwrap(), pool.acquire(|| false).unwrap()];
        // Switching from Unreadable `[0xff]` to V8-protected binary is a classification change.
        let mut v8_payload = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
        v8_payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        fs::write(&link, &v8_payload).unwrap();
        assert!(
            view.retry_unread(path),
            "retry_unread must notify when an Unreadable file becomes ProtectedBinary"
        );
        fs::write(&link, "Procedure Fixed()\nEndProcedure\n").unwrap();
        assert!(view.retry_unread(path));
        drop(busy);
        wait(
            || matches!(session.worktree_index(), Ok(Some(ref live)) if live.files.unread_files() == 0),
        );
    });
}

#[test]
fn worktree_reconciles_a_saved_module_changed_between_snapshot_and_index() {
    with_saved_module(None, |owner, session, pool, path| {
        let base = owner.diagnostics().workspace_snapshot().unwrap();
        let view = session.diagnostics().worktree.as_ref().unwrap();
        for delete in [true, false] {
            let index = published_index(&session);
            let current = published_snapshot(&session);
            let root = &index.files;
            assert_eq!(root.modules.len(), 1);
            // The real worker saw a readable BSL file. Change the disk before
            // that snapshot's input is opened to build its search documents.
            if delete {
                fs::remove_file(path).unwrap();
            } else {
                fs::write(path, [0xff]).unwrap();
            }
            let mut charge = pool.reserve(0).unwrap();
            let result = SessionFiles::build(
                view.control.view.clone(),
                &base,
                &current,
                root.shared.clone(),
                root.roots.clone(),
                &mut charge,
                &|| false,
            );
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
            view.notify(path);
            wait(|| {
                matches!(session.worktree_index(), Ok(Some(ref live))
                if live.files.modules.is_empty() && live.files.unread_files() == usize::from(!delete))
            });
            fs::write(path, "Procedure Restored()\nEndProcedure\n").unwrap();
            view.notify(path);
            wait(|| {
                matches!(session.worktree_index(), Ok(Some(ref live))
                if live.search.lexical_hits("Restored", 1).len() == 1)
            });
        }
    });
}

#[test]
fn worktree_editor_capacity_failure_precedes_resident_cleanup() {
    with_saved_module(None, |owner, session, _, _| {
        let handle = session.workspace_handle();
        let writer = handle.disk_gate().begin_write(Duration::from_secs(5), &|| false).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        // Cleanup cannot acquire the resident until this request releases it.
        // The editor must already see a terminal error, never the old snapshot.
        let result = std::thread::scope(|scope| {
            let mut observed = None;
            crate::diagnostics_state::test_support::while_resident_busy(
                session.diagnostics(),
                || {
                    scope.spawn(move || {
                        let failure = handle.reserve_editor(usize::MAX).err().unwrap();
                        assert_eq!(failure.kind(), io::ErrorKind::OutOfMemory);
                        let status = handle.readiness();
                        let unavailable = matches!(handle.snapshot(), WorkspaceRead::Failed(_));
                        let rejected = matches!(handle.request_analysis(),
                            WorkspaceRead::Failed(ref e) if e == pool::EXHAUSTED);
                        let _ = send.send((status, unavailable, rejected));
                    });
                    observed = receive
                        .recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(3)))
                        .ok();
                },
            );
            observed.expect("editor waited for a busy resident")
        });
        assert!(matches!(result.0, WorkspaceReadiness::Failed(ref e) if e == pool::EXHAUSTED));
        writer.finish();
        assert!(result.1);
        assert!(result.2, "a pending write hid the terminal failure");
        assert!(ready(&owner.workspace_handle()));
    });
}

#[test]
fn worktree_close_releases_while_a_neighbor_still_holds_the_base_resident() {
    with_saved_module(None, |owner, session, pool, _| {
        let view = session.diagnostics().worktree.as_ref().unwrap();
        let wake = view.control.events.clone();
        let pins = view.control.opener.clone();
        crate::diagnostics_state::test_support::while_resident_busy(owner.diagnostics(), || {
            // Passing two wakes forces the worker to observe the busy resident.
            // Neither the worker nor its directory watches should queue behind it.
            let deadline = std::time::Instant::now() + pool.max_request_time() * 2;
            for _ in 0..2 {
                while wake.try_send(()).is_err() {
                    assert!(std::time::Instant::now() < deadline, "blocked on the base reader");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            drop(session);
            while pool.used() != 0 || pins.upgrade().is_some() {
                assert!(std::time::Instant::now() < deadline, "still holding the session");
                std::thread::sleep(Duration::from_millis(10));
            }
        });
    });
}

#[test]
fn empty_rescan_during_embedding_keeps_the_paid_result() {
    let (url, latch) = crate::state::test_support::spawn_latched_embedding_server(vec![1., 0., 0.]);
    with_saved_module_budget(Some(&url), Some((2, 65536)), |_, session, _, _| {
        latch.wait_for_request();
        let view = session.diagnostics().worktree.as_ref().unwrap();
        let index = published_index(&session);
        view.rescan();
        latch.release();
        wait(|| {
            matches!(session.worktree_index(), Ok(Some(ref live))
                if Arc::ptr_eq(live, &index) && live.search.status().embedded == 1)
        });
        let status = index.search.status();
        assert_eq!(status.embedded, 1);
        assert_eq!(status.usage.requests, 1);
        assert_eq!(latch.request_count(), 1);
    });
}

#[test]
fn worktree_publication_has_priority_over_an_inflight_embedding_batch() {
    let (url, latch) = crate::state::test_support::spawn_latched_embedding_server(vec![1., 0., 0.]);
    with_saved_module(Some(&url), |_, session, pool, path| {
        latch.wait_for_request();
        // Keep enough for one publication, but not the publication plus
        // the HTTP body. Hold this unrelated allocation throughout the test.
        let _pressure = pool.reserve(6 * pool::INITIAL - pool.used() - 256 * 1024).unwrap();
        let view = session.diagnostics().worktree.as_ref().unwrap();
        fs::write(path, "Procedure Edited() Export\nEndProcedure\n").unwrap();
        view.notify(path);
        wait(|| {
            pool.vector_is_yielding() || lock_recover(&view.control.published).failed.is_some()
        });
        latch.release();
        wait(|| match session.worktree_index() {
            Ok(Some(live)) => {
                let hits = live.search.lexical_hits("Edited", 1);
                if hits.is_empty() {
                    return false;
                }
                let key = live.files.modules.keys().next().unwrap();
                assert!(live.graph.method_id(key, "Edited").is_some());
                let status = live.search.status();
                assert_eq!(status.usage.requests, 1);
                assert_eq!(status.embedded, 0);
                true
            }
            Err(error) if error != LOADING => {
                panic!("a temporary reservation killed the session: {error}")
            }
            _ => false,
        });
        assert_eq!(latch.request_count(), 1);
    });
}

#[test]
fn worktree_graph_status_during_publication_is_structured_without_retrying() {
    use rmcp::ServiceExt;
    with_saved_module(None, |_, session, pool, _| {
        let _busy = [pool.acquire(|| false).unwrap(), pool.acquire(|| false).unwrap()];
        let call = rmcp::model::CallToolRequestParams::new("metadata");
        let read = request_view(&session, &call).unwrap().unwrap();
        let stale_miss = rmcp::ErrorData::invalid_params("object not found", None);
        session.diagnostics().worktree.as_ref().unwrap().rescan();
        assert_eq!(read.finish(Err(stale_miss)).unwrap_err().data.unwrap()["code"], LOADING);
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
            async {
                let server = crate::McpServer::new(crate::McpProfile::Workspace, session.clone());
                let (client_io, server_io) = tokio::io::duplex(128 * 1024);
                let task = tokio::spawn(async move {
                    server.serve(server_io).await.unwrap().waiting().await.unwrap()
                });
                let client = ().serve(client_io).await.unwrap();
                let args = serde_json::from_value(serde_json::json!({"action":"status"})).unwrap();
                let request = rmcp::model::CallToolRequestParams::new("graph").with_arguments(args);
                let result = client.call_tool(request).await.unwrap();
                let body = result.structured_content.unwrap();
                assert_eq!(body["state"], "loading", "{body}");
                assert!(body["indexing"].is_object(), "{body}");
                assert_eq!(body["coverage"]["status"], "partial");
                client.cancel().await.unwrap();
                task.await.unwrap();
            },
        );
    });
}

#[test]
fn worktree_read_syntax_and_opener_respect_source_pause() {
    with_saved_module(None, |_, session, pool, path| {
        struct Unregister(PathBuf);
        impl Drop for Unregister {
            fn drop(&mut self) {
                let _ = stdx::read_gate::resume(&self.0);
                stdx::read_gate::unregister(&self.0);
            }
        }
        let view = session.diagnostics().worktree.as_ref().unwrap();
        let root = view.project().root.as_path();
        stdx::read_gate::register(root);
        let _guard = Unregister(root.to_path_buf());
        assert!(view.read_syntax(path).unwrap().is_some());

        stdx::read_gate::pause(root, Duration::from_secs(60)).unwrap();
        assert_eq!(
            view.read_syntax(path).unwrap(),
            None,
            "worktree syntax read must defer while source_pause is active"
        );
        // Hold the publication permits so the background worker does not drain pending
        // before we assert that both paths were queued during the pause.
        let busy = [pool.acquire(|| false).unwrap(), pool.acquire(|| false).unwrap()];
        let started = std::time::Instant::now();
        assert!(
            matches!(view.refresh(path), WorkspaceRead::Busy),
            "worktree refresh on the LSP loop must defer immediately while source_pause is active"
        );
        assert!(started.elapsed() < Duration::from_secs(2), "refresh blocked during pause");
        let second = path.with_file_name("Second.bsl");
        assert!(matches!(view.refresh(&second), WorkspaceRead::Busy));
        {
            let pending = lock_recover(&view.control.pending);
            assert!(
                pending.full || pending.paths.contains(&second),
                "subsequent saves during pause must still queue for reconciliation"
            );
        }
        drop(busy);
        let opener = view.control.opener().unwrap();
        assert!(
            opener.open_unless_paused(path).unwrap().is_none(),
            "worktree DiskFileOpener must defer while source_pause is active"
        );
        {
            let _outer = stdx::read_gate::with_thread_cancel(|| true);
            let _inner = stdx::read_gate::with_thread_cancel(|| false);
            assert!(
                opener.open_until(path, &|| false).unwrap().is_none(),
                "nested with_thread_cancel must preserve outer cancellation"
            );
        }

        stdx::read_gate::resume(root).unwrap();
        assert!(view.read_syntax(path).unwrap().is_some());
    });
}

#[test]
fn worktree_close_cancels_read_gate_wait_and_releases_pool() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["main", "original", "small"] {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("Configuration.xml"),
            r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#,
        )
        .unwrap();
        fs::write(path.join("Module.bsl"), "Procedure P()\nEndProcedure").unwrap();
    }
    let form_dir = root.join("small/CommonForms/Local/Ext");
    fs::create_dir_all(&form_dir).unwrap();
    fs::write(form_dir.join("Form.bin"), b"first").unwrap();
    fs::write(
        root.join("bsl-analyzer.toml"),
        "[source]\nroot='main'\nextensions=[{name='Extra',path='original'}]\n",
    )
    .unwrap();
    let project = project_model::Project::new(&root).unwrap();
    let cache_dir = stdx::test_temp::tempdir().unwrap();
    let cache =
        WorkspaceCacheLayout::for_project(&project, Some(cache_dir.path()), &root, None).unwrap();
    let state = SharedState::shared_workspace_with_cache_and_prefixes(
        root.clone(),
        cache.clone(),
        None,
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let base = state.workspace_handle();
    wait(|| ready(&base));
    let pool = Pool::new(5 * pool::INITIAL, 1, Duration::from_secs(1));
    let view = project.with_worktree_extensions(&[("Extra".into(), "small".into())]).unwrap();
    let handle = state.worktree_handle(pool.admit(view, cache, None).unwrap().unwrap());
    wait(|| ready(&handle));

    struct Unregister(PathBuf);
    impl Drop for Unregister {
        fn drop(&mut self) {
            let _ = stdx::read_gate::resume(&self.0);
            stdx::read_gate::unregister(&self.0);
        }
    }
    stdx::read_gate::register(&root);
    let _guard = Unregister(root.clone());
    stdx::read_gate::pause(&root, Duration::from_secs(120)).unwrap();
    // Force the background worktree worker into a read_gate wait on the replacement root.
    assert!(handle.notify_changed_path(&root.join("small/Module.bsl")));
    std::thread::sleep(Duration::from_millis(200));
    drop(handle);
    // Closing the handle must cancel the pause wait and release pool memory before resume.
    wait(|| pool.used() == 0);
    drop(_guard);
    drop(base);
    state.shutdown();
}
