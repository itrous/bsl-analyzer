use std::{sync::Arc, time::Instant};

use anyhow::Result;
use base_db::FileIdInput;
use ide::file_diagnostics_result_query;
use line_index::LineIndex;
use lsp_server::Notification;
use lsp_types::{
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, PublishDiagnosticsParams, Url,
};
use salsa::Database as _;

use crate::global_state::{GlobalState, Task};

fn is_handled_uri(uri: &Url) -> bool {
    uri.to_file_path().map(|p| project_model::is_bsl_source_path(&p)).unwrap_or(false)
}

/// Whether `uri` names a document the project's `[source].exclude` took out. Such a
/// document stays in the editor's buffer set but is never analysed - unless the client
/// opened it while it was excluded: a path the client names is one the user is looking at.
pub(crate) fn is_excluded_document(state: &GlobalState, uri: &Url) -> bool {
    !state.client_named_excluded.contains(uri) && path_matches_source_exclusion(state, uri)
}

/// Whether the exclusions cover the path of `uri`, whoever asked for it.
fn path_matches_source_exclusion(state: &GlobalState, uri: &Url) -> bool {
    if let Some(owner) = state.analysis_host.owner().filter(|owner| owner.is_worktree()) {
        // This document may still be opened as an editor-only detached buffer.
        if uri.to_file_path().is_ok_and(|path| owner.permits_worktree_document(&path) != Ok(true)) {
            return true;
        }
    }
    let owned_project = state.project.is_some();
    let project = state.project.clone().or_else(|| {
        state.analysis_host.owner().and_then(|owner| match owner.project() {
            mcp_server::WorkspaceRead::Ready(project) => Some(project),
            _ => None,
        })
    });
    uri.to_file_path().is_ok_and(|path| match project {
        Some(project) => {
            if owned_project {
                state.source_exclusions.is_excluded_resolved(&path)
                    || state.colliding_edt_filter.is_colliding_resolved(&path)
            } else {
                let roots = project.source_roots();
                let exclusions = project.source_exclusions().respelled_under(&roots);
                exclusions.is_excluded_resolved(&path)
                    || project_model::source_set::CollidingEdtFilter::new_in_scope(
                        &roots,
                        &exclusions,
                    )
                    .is_colliding_resolved(&path)
            }
        }
        None => {
            state.analysis_host.owner().is_none()
                && (state.source_exclusions.is_excluded_resolved(&path)
                    || state.is_colliding_edt_source(&path))
        }
    })
}

/// After a reload installed new exclusions: a client-named document they no longer cover
/// is an ordinary member of the project from now on, analysed and indexed like any other.
/// The opposite move is not made here: a document open before an exclusion began to
/// cover it is withdrawn, not admitted (the asymmetry the owner kept).
pub(crate) fn forget_lifted_client_named(state: &mut GlobalState) {
    let lifted: Vec<Url> = state
        .client_named_excluded
        .iter()
        .filter(|uri| !path_matches_source_exclusion(state, uri))
        .cloned()
        .collect();
    for uri in &lifted {
        state.client_named_excluded.remove(uri);
    }
}

/// The first project a session adopts (a shared session learns it from the owner after
/// the editor already restored its tabs): every open document its exclusions cover was
/// opened while they were in force, only not yet known, so it is client-named. Later
/// adoptions do not do this — a document open before an exclusion began to cover it is
/// withdrawn.
pub(crate) fn name_documents_opened_before_the_first_project(state: &mut GlobalState) {
    let covered: Vec<Url> = state
        .opened_document_uris()
        .into_iter()
        .filter(|uri| is_handled_uri(uri) && path_matches_source_exclusion(state, uri))
        .collect();
    for uri in covered {
        tracing::info!(%uri, "document opened before the project was known is excluded; analysed as a client-named buffer");
        state.client_named_excluded.insert(uri);
    }
}

/// Documents opened while the initial platform help loaded: only those already covered by
/// `initial_exclusions` (or colliding EDT layout) stay client-named. Exclusions added to
/// `bsl-analyzer.toml` during that window must withdraw the open tab instead of keeping it
/// analysed.
pub(crate) fn name_documents_excluded_at_startup(
    state: &mut GlobalState,
    initial_exclusions: &project_model::ExcludedPaths,
) {
    let roots =
        state.project.as_ref().map(project_model::Project::source_roots).unwrap_or_default();
    let initial = initial_exclusions.respelled_under(&roots);
    let covered: Vec<Url> = state
        .opened_document_uris()
        .into_iter()
        .filter(|uri| {
            is_handled_uri(uri)
                && crate::lsp::file_id(state, uri).is_ok_and(|id| state.open_files.contains(&id))
                && path_matches_source_exclusion(state, uri)
                && uri.to_file_path().is_ok_and(|path| {
                    initial.is_excluded_resolved(&path)
                        || state.colliding_edt_filter.is_colliding_resolved(&path)
                })
        })
        .collect();
    for uri in covered {
        tracing::info!(%uri, "document opened before the project was known is excluded; analysed as a client-named buffer");
        state.client_named_excluded.insert(uri);
    }
}

/// Cancel whatever diagnostics work is pending for `uri` and clear what was published
/// for it, from either stream. The generation moves on too: a result already computed
/// and queued must not be published after the withdrawal, while the buffer stays open.
pub(crate) fn withdraw_document_diagnostics(state: &mut GlobalState, uri: &Url) {
    if let Some(token) = state.diagnostics_tokens.remove(uri) {
        token.cancel();
    }
    *state.diagnostics_generation.entry(uri.clone()).or_insert(0) += 1;
    state.clear_batch_push_for(uri);
    let params = PublishDiagnosticsParams { uri: uri.clone(), diagnostics: vec![], version: None };
    let notification = Notification::new("textDocument/publishDiagnostics".to_string(), params);
    if let Err(error) = state.sender.send(notification.into()) {
        tracing::warn!(%uri, %error, "could not withdraw diagnostics of an excluded document");
    }
}

pub fn schedule_diagnostics(state: &mut GlobalState, uri: &Url) {
    // A pull-capable client with the feature enabled drives diagnostics via
    // `textDocument/diagnostic`; publishing here too would double-report open buffers.
    if state.pull_diagnostics_active {
        tracing::debug!(%uri, "push diagnostics suppressed: client pulls diagnostics");
        return;
    }

    // While the workspace is still loading, the source root and metadata
    // substrate are incomplete: a result computed now is either cancelled by
    // the next streamed VFS batch (each drain bumps the Salsa revision) or
    // published against a half-loaded world as false positives. The vfs_done
    // finalize reschedules every open document, so deferring loses nothing.
    if !state.vfs_done {
        tracing::debug!(%uri, "diagnostics deferred until workspace load completes");
        return;
    }

    let Ok(disk_read) = state.prepare_disk_read() else {
        state.enqueue_pending_diagnostics(uri.clone());
        return;
    };

    if is_excluded_document(state, uri) {
        tracing::debug!(%uri, "diagnostics skipped: document is excluded by [source].exclude");
        return;
    }

    // A saturated task pool must not park the event loop in the bounded job
    // queue (nor pin a db clone into a queued closure). Requeue instead — the
    // loop bottom retries once a finishing worker frees a slot. Checked before
    // cancelling the previous token, so an in-flight result survives the defer.
    if !state.task_pool.pool.has_capacity() {
        tracing::debug!(%uri, "task pool saturated; diagnostics requeued");
        state.enqueue_pending_diagnostics(uri.clone());
        return;
    }

    if let Some(prev) = state.diagnostics_tokens.remove(uri) {
        prev.cancel();
    }

    let file_id = match crate::lsp::file_id(state, uri) {
        Ok(id) => id,
        Err(_) => return,
    };
    let text = match state.mem_docs.get(uri) {
        Some(t) => t,
        None => return,
    };
    let Some(version) = state.mem_docs.get_version(uri) else { return };
    let path = uri.to_file_path().ok();
    let workspace_root = state.workspace_root.clone();
    let diagnostics_baseline = Arc::clone(&state.diagnostics_baseline);

    // Advance the generation only once the schedule will actually spawn, so a
    // no-op call (unresolved file / not an open buffer) cannot orphan a prior
    // in-flight result by leaving `current` ahead of every spawned task.
    let generation = {
        let g = state.diagnostics_generation.entry(uri.clone()).or_insert(0);
        *g += 1;
        *g
    };

    let db = state.analysis_host.raw_database().clone();
    disk_read.register_cancel(db.cancellation_token());
    let dispatched = crate::global_state::DispatchStamp::of(&db);
    state.diagnostics_tokens.insert(uri.clone(), db.cancellation_token());
    state.parked_diagnostics.remove(uri);
    let mut config = state.diagnostics_config().clone();
    // An edited-but-unsaved buffer no longer matches the disk state the
    // vendor-diff scope was computed against: analyze it whole-file until the
    // save rebuilds the scope.
    if config.scope.is_some() && state.scope_dirty_docs.contains(uri) {
        config.scope = None;
    }
    // A file without a path cannot be placed in the scope after the fact, so it keeps
    // the ordinary gate.
    let late_scope = config.scope.clone().filter(|_| {
        path.is_some()
            && crate::diagnostics_baseline::defers_scope_line_gate(&diagnostics_baseline, true)
    });
    config.defer_scope_line_gate = late_scope.is_some();
    let position_encoding = state.position_encoding;
    let code_descriptions = crate::lsp::to_proto::CodeDescriptions::from_client_support(
        state.supports_code_description,
    );
    let client_tags = state.supports_diagnostic_tags;
    let uri = uri.clone();
    let queued_at = Instant::now();
    tracing::info!(%uri, generation, vfs_done = state.vfs_done, "diagnostics scheduled");

    let retry_uri = uri.clone();
    let analysis_guard = state.note_analysis_spawned();
    let spawned = state.task_pool.pool.try_spawn(move || {
        let _analysis_guard = analysis_guard;
        let started_at = Instant::now();
        let queue_wait_ms = started_at.duration_since(queued_at).as_millis() as u64;
        tracing::info!(%uri, generation, queue_wait_ms, "diagnostics worker started");
        let result = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            let file_id_input = FileIdInput::new(&db, file_id);
            let config_id = base_db::DiagnosticsConfigId::new(&db, config);
            let result = file_diagnostics_result_query(&db, file_id_input, config_id);
            if let Some(reason) = result.completeness.incomplete_reason() {
                Err(reason)
            } else {
                let ide_diagnostics = crate::diagnostics_baseline::active_for_publication(
                    &diagnostics_baseline,
                    workspace_root.as_deref(),
                    path.as_deref(),
                    &text,
                    result.diagnostics.to_vec(),
                    late_scope.as_deref(),
                );
                let line_index = LineIndex::new(&text);
                Ok(crate::lsp::diagnostics_with_encoding(
                    &line_index,
                    &text,
                    &ide_diagnostics,
                    position_encoding,
                    code_descriptions,
                    client_tags,
                ))
            }
        }));
        let compute_ms = started_at.elapsed().as_millis() as u64;

        let cancelled = Task::DiagnosticsCancelled {
            uri: uri.clone(),
            version,
            generation,
            kind: salsa::Cancelled::Local,
            dispatched,
            completed_at: Instant::now(),
        };
        let task = match result {
            Ok(Ok(diagnostics)) => {
                tracing::info!(
                    %uri,
                    queue_wait_ms,
                    compute_ms,
                    diagnostic_count = diagnostics.len(),
                    "diagnostics ready",
                );
                Task::DiagnosticsReady {
                    uri,
                    diagnostics,
                    version,
                    generation,
                    completed_at: Instant::now(),
                }
            }
            Ok(Err(reason)) => Task::DiagnosticsIncomplete {
                uri,
                reason,
                version,
                generation,
                completed_at: Instant::now(),
            },
            Err(kind) => {
                tracing::debug!(%uri, ?kind, queue_wait_ms, compute_ms, "diagnostics cancelled");
                Task::DiagnosticsCancelled {
                    uri,
                    version,
                    generation,
                    kind,
                    dispatched,
                    completed_at: Instant::now(),
                }
            }
        };
        Task::DiskReadCompleted {
            epoch: disk_read.epoch(),
            task: Box::new(task),
            cancelled: Box::new(cancelled),
        }
    });
    if spawned.is_err() {
        // Unreachable after the capacity check above; kept so a queue hiccup
        // degrades to a deferred publish instead of a lost one. The dropped
        // job's guard already posted its AnalysisJobFinished.
        tracing::warn!(uri = %retry_uri, "task pool rejected diagnostics job; requeued");
        state.diagnostics_tokens.remove(&retry_uri);
        state.enqueue_pending_diagnostics(retry_uri);
    }
}

/// Refresh what the client derives from analysis after the view caught up with changes
/// the owner published. Whichever event applied them, the `SharedWorkspaceChanged`
/// queued for that publication later finds the view current, so the event that applied
/// them is the only one left to tell open documents.
pub(crate) fn refresh_after_shared_catch_up(state: &mut GlobalState) {
    if !state.vfs_done {
        return;
    }
    for uri in state.opened_document_uris() {
        schedule_diagnostics(state, &uri);
    }
    state.request_semantic_tokens_refresh();
    state.request_workspace_diagnostic_refresh();
}

/// Replay authoritative buffers while the caller owns terminal disk state or a read ticket.
pub(crate) fn replay_open_documents_after_disk_transaction(state: &mut GlobalState) -> Result<()> {
    use base_db::SourceDatabase as _;
    let previous: rustc_hash::FxHashSet<_> =
        state.open_files.iter().chain(state.open_file_uri_ids.values()).copied().collect();
    let mut documents = Vec::new();
    for uri in state.opened_document_uris() {
        if !is_handled_uri(&uri) || is_excluded_document(state, &uri) {
            continue;
        }
        let Some(text) = state.mem_docs.get(&uri) else { continue };
        let file_id = state.vfs_file_for_url(&uri)?;
        let path = state.vfs.read().file_path(file_id).as_path().to_path_buf();
        documents.push((uri, file_id, path, Arc::<str>::from(text.as_str())));
    }
    documents.sort_by(|left, right| left.0.cmp(&right.0));
    let mut overlay_ids = rustc_hash::FxHashSet::default();
    let overlays: Vec<_> =
        documents.iter().filter(|(_, id, _, _)| overlay_ids.insert(*id)).collect();
    let current: rustc_hash::FxHashSet<_> = documents.iter().map(|(_, id, _, _)| *id).collect();
    // A client-named excluded file whose buffer was closed while the disk gate was held
    // leaves the VFS, as an undeferred close would take it out, instead of turning
    // into a disk-backed member of the index it never belonged to.
    let closed_excluded: Vec<(vfs::FileId, vfs::VfsPath)> = {
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
        previous
            .difference(&current)
            .filter(|file_id| state.is_file_id_excluded(**file_id, &mut resolved))
            .filter_map(|file_id| {
                let vfs = state.vfs.read();
                vfs.exists(*file_id).then(|| (*file_id, vfs.file_path(*file_id).clone()))
            })
            .collect()
    };
    state.analysis_host.request_cancellation();
    state.open_files = current.clone();
    state.open_file_uri_ids = documents.iter().map(|(uri, id, _, _)| (uri.clone(), *id)).collect();
    if state.analysis_host.is_shared() {
        state.ensure_shared_view();
        if let Some(view) = state.analysis_host.view_mut() {
            for file_id in previous.difference(&current) {
                view.close(*file_id);
            }
            for (_, id, path, text) in &overlays {
                view.open(*id, path.clone(), text.clone());
            }
        }
        let mut vfs = state.vfs.write();
        for (_, path) in &closed_excluded {
            vfs.set_file_contents(path.clone(), None);
        }
        for (_, _, path, text) in &overlays {
            vfs.set_file_contents(vfs::VfsPath::new(path), Some(text.clone()));
        }
        let _ = vfs.take_changes();
        drop(vfs);
        if !closed_excluded.is_empty() {
            state.mark_shared_view_changed();
        }
        state.mark_shared_buffers_changed();
    } else {
        {
            let mut vfs = state.vfs.write();
            for (_, path) in &closed_excluded {
                vfs.set_file_contents(path.clone(), None);
            }
            for (_, _, path, text) in &overlays {
                vfs.set_file_contents(vfs::VfsPath::new(path), Some(text.clone()));
            }
        }
        state.process_changes(false);
        let mut protected_replays: Vec<(vfs::FileId, vfs::VfsPath)> = Vec::new();
        for file_id in previous.difference(&current) {
            if closed_excluded.iter().any(|(evicted, _)| evicted == file_id) {
                continue;
            }
            let vfs_path = state.vfs.read().file_path(*file_id).clone();
            let disk_protected = stdx::read_gate::read_unless_paused(vfs_path.as_path())
                .ok()
                .flatten()
                .as_deref()
                .is_some_and(bsl_metadata::source_layout::is_protected_module_bytes);
            if disk_protected {
                protected_replays.push((*file_id, vfs_path));
                continue;
            }
            let db = state.analysis_host.raw_database_mut();
            if let Some(input) = db.try_file_revision_input(*file_id) {
                let revision = input.revision(db);
                db.set_file_revision_from_disk(*file_id, revision);
            }
        }
        if !protected_replays.is_empty() {
            let mut touched = Vec::with_capacity(protected_replays.len());
            let mut changes = Vec::with_capacity(protected_replays.len());
            {
                let mut vfs = state.vfs.write();
                for (file_id, vfs_path) in protected_replays {
                    touched.push(vfs_path.as_path().to_path_buf());
                    vfs.set_file_contents(vfs_path.clone(), None);
                    changes.push(ide_host_core::SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(ide_host_core::BatchTextSource::ProtectedBinary),
                    });
                }
                let _ = vfs.take_changes();
            }
            ide_host_core::apply_source_batch(
                state.analysis_host.raw_database_mut(),
                base_db::BSL_SOURCE_ROOT,
                changes,
            );
            if state.vfs_done {
                if state.project_roots_paused() {
                    state.pending_paused_metadata_substrate.extend(touched);
                } else {
                    state.refresh_metadata_substrate(&touched);
                }
            }
        }
        let db = state.analysis_host.raw_database_mut();
        for (_, file_id, _, text) in &overlays {
            ide_host_core::set_file_text_source(
                db,
                *file_id,
                ide_host_core::FileTextSource::Overlay(text),
            );
        }
    }
    for (uri, _, _, _) in documents {
        state.enqueue_pending_diagnostics(uri);
    }
    state.sync_detached_sources();
    state.metadata_rename.buffers_deferred = false;
    Ok(())
}

/// Put an editor buffer into the shared session's view as an open document, the
/// view's text for `file_id` from then on.
pub(crate) fn open_shared_document(
    state: &mut GlobalState,
    uri: &Url,
    file_id: vfs::FileId,
    text: &str,
) {
    let Ok(_disk_read) = state.prepare_disk_read() else {
        state.metadata_rename.buffers_deferred = true;
        state.enqueue_pending_diagnostics(uri.clone());
        return;
    };
    let Some(owner) = state.analysis_host.owner().cloned() else { return };
    state.open_file_uri_ids.insert(uri.clone(), file_id);
    state.ensure_shared_view();
    let path = state.vfs.read().file_path(file_id).as_path().to_path_buf();
    state.open_files.insert(file_id);
    if let Some(view) = state.analysis_host.view_mut() {
        view.open(file_id, path.clone(), Arc::from(text));
    }
    if state.client_named_excluded.contains(uri) {
        state.sync_detached_sources();
    }
    state.mark_shared_buffers_changed();
    state.schedule_shared_seed();
    let vfs_path = vfs::VfsPath::new(path);
    let mut vfs = state.vfs.write();
    vfs.set_file_contents(vfs_path, Some(Arc::from(text)));
    let _ = vfs.take_changes();
    drop(vfs);
    state.vfs_done = matches!(
        owner.readiness(),
        mcp_server::WorkspaceReadiness::Ready { .. }
            | mcp_server::WorkspaceReadiness::Frozen { .. }
    ) && state.shared_view_seeded;
    state.hand_batch_push_to_open_document(uri);
    if state.vfs_done {
        preload_dependencies(state, file_id);
    }
    schedule_diagnostics(state, uri);
}

pub fn handle_did_open(state: &mut GlobalState, params: DidOpenTextDocumentParams) -> Result<()> {
    let _p = tracing::info_span!("handle_did_open", uri = %params.text_document.uri).entered();
    if !is_handled_uri(&params.text_document.uri) {
        tracing::debug!(uri = %params.text_document.uri, "didOpen: ignoring non-BSL file");
        return Ok(());
    }
    let start = Instant::now();
    let vfs_done = state.vfs_done;

    let uri = params.text_document.uri;
    let text = params.text_document.text;
    let version = params.text_document.version;

    tracing::debug!("Document opened: {} (version {})", uri, version);

    let reservation = match state.analysis_host.owner().filter(|o| o.is_worktree()) {
        Some(owner) => {
            match owner.reserve_editor(crate::mem_docs::document_bytes(&uri, text.capacity())) {
                Ok(charge) => charge,
                Err(error) => {
                    state.show_error_message(error.to_string());
                    state.shutdown_requested = true;
                    return Ok(());
                }
            }
        }
        None => None,
    };
    // Flush any deferred pre-open exclusion reload before inserting `uri` into `mem_docs`,
    // so `readmit_open_documents` only touches previously open buffers and does not seed
    // the VFS with a brand-new unsaved file before `existed_on_disk` is checked.
    crate::help_bootstrap::flush_pending_exclusions(state);

    state.mem_docs.insert_reserved(uri.clone(), text.clone(), version, reservation);

    // `exclude` keeps a directory out of the index; it does not refuse a buffer the
    // client opened. Only this one file is admitted: nothing walks its directory.
    // Recorded before the disk gate: a deferred open is replayed later, and the
    // replay must already know the client named this path.
    if state.pending_paused_exclusions_refresh
        == Some(crate::help_bootstrap::PendingPausedRefresh::AfterConfigSave)
        && state.workspace_root.is_none()
    {
        state.pending_opened_after_paused_save.insert(uri.clone());
    }
    if path_matches_source_exclusion(state, &uri) {
        tracing::info!(%uri, "didOpen: document is excluded by [source].exclude; analysed as a client-named buffer");
        state.client_named_excluded.insert(uri.clone());
    }

    let Ok(_disk_read) = state.prepare_disk_read() else {
        state.metadata_rename.buffers_deferred = true;
        state.enqueue_pending_diagnostics(uri);
        return Ok(());
    };

    let file_id = state.vfs_file_for_url(&uri)?;
    let existed_on_disk = state.vfs.read().exists(file_id)
        || uri.to_file_path().ok().is_some_and(|path| std::fs::symlink_metadata(path).is_ok());
    if existed_on_disk {
        state.open_disk_existing.insert(file_id);
    } else {
        state.open_disk_existing.remove(&file_id);
    }
    state.pending_closed_rekeys.retain(|(id, _, _)| *id != file_id);
    if state.analysis_host.is_shared() {
        open_shared_document(state, &uri, file_id, &text);
        return Ok(());
    }
    // Mark open BEFORE process_changes so the edit is stored as a resident
    // overlay (authoritative for unsaved content), not disk-backed.
    state.open_files.insert(file_id);

    {
        let vfs_path = vfs::VfsPath::new(
            uri.to_file_path().map_err(|()| anyhow::anyhow!("Not a file URI: {}", uri))?,
        );
        let mut vfs = state.vfs.write();
        vfs.set_file_contents(vfs_path, Some(Arc::from(text.as_str())));
    }

    let process_start = Instant::now();
    state.process_changes(!vfs_done);
    let process_changes_ms = process_start.elapsed().as_millis() as u64;
    if state.client_named_excluded.contains(&uri) {
        state.sync_detached_sources();
    }

    // An open buffer must be the resident overlay. The VFS dedups by content
    // hash, so a reopen whose buffer matches the last known content produces no
    // change event and `process_changes` never runs — yet didClose re-keyed the
    // file to its disk revision, and disk bytes differ from the editor buffer
    // when the file carries a BOM (the editor strips it). Left disk-backed, every
    // text offset is computed over the BOM'd disk text while positions are mapped
    // through the BOM-less editor text, shifting all ranges. Re-pin explicitly.
    {
        use base_db::SourceDatabase as _;
        if state.analysis_host.raw_database().try_file_text_input(file_id).is_none() {
            state.analysis_host.request_cancellation();
            let db = state.analysis_host.raw_database_mut();
            ide_host_core::set_file_text_source(
                db,
                file_id,
                ide_host_core::FileTextSource::Overlay(&text),
            );
        }
    }

    // During the initial load dependency discovery walks a cold, incomplete
    // database and warms caches the next revision bump throws away, while the
    // pool is busy with the load itself. The vfs_done finalize preloads open
    // documents instead.
    let preload_start = Instant::now();
    if vfs_done {
        preload_dependencies(state, file_id);
    }
    let preload_dispatch_ms = preload_start.elapsed().as_millis() as u64;

    // Hand the file off from the deferred batch (Stream B) to the interactive stream, so
    // the open document is the sole owner and the two streams never double-report it.
    state.hand_batch_push_to_open_document(&uri);

    schedule_diagnostics(state, &uri);

    tracing::info!(
        %uri,
        vfs_done,
        process_changes_ms,
        preload_dispatch_ms,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "handle_did_open complete",
    );

    Ok(())
}

pub(crate) fn preload_dependencies(state: &mut GlobalState, file_id: vfs::FileId) {
    // Cache warming is an optimisation: when the task pool is saturated, skip
    // it (the analysis that needed the caches warms them itself) rather than
    // park the event loop in the bounded job queue.
    if !state.task_pool.pool.has_capacity() {
        tracing::debug!(file_id = file_id.0, "task pool saturated; preload skipped");
        return;
    }

    let Ok(disk_read) = state.prepare_disk_read() else { return };

    // Discovery belongs in the job, not here: asking the database what this file
    // depends on is itself a query, and on the event loop it holds up every other
    // notification for as long as it takes. The job carries the exclusion test with
    // it, so a dependency the exclusions now cover keeps its id, tombstoned, and is
    // still not warmed. One consequence is worth having: the discovery is now
    // cancellable, because the token covers the whole job and not just the warming.
    let analysis = state.analysis_host.analysis();
    let filter = state.exclusion_filter();
    let task = analysis.warm_dependencies_task(file_id, move |deps| filter.retain_included(deps));

    if let Some(prev) = state.preload_tokens.remove(&file_id) {
        prev.cancel();
    }
    disk_read.register_cancel(task.cancellation_token());
    state.preload_tokens.insert(file_id, task.cancellation_token());
    let queued_at = Instant::now();

    let analysis_guard = state.note_analysis_spawned();
    let spawned = state.task_pool.pool.try_spawn(move || {
        let _disk_read = disk_read;
        let _analysis_guard = analysis_guard;
        let started_at = Instant::now();
        let queue_wait_ms = started_at.duration_since(queued_at).as_millis() as u64;
        let count = match salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| task.run())) {
            Ok(warmed) => {
                tracing::info!(
                    file_id = file_id.0,
                    dep_count = warmed.warmed,
                    discover_ms = warmed.discover_ms,
                    queue_wait_ms,
                    run_ms = started_at.elapsed().as_millis() as u64,
                    "preload: dependencies discovered and warmed",
                );
                warmed.warmed
            }
            Err(_) => {
                tracing::debug!(
                    file_id = file_id.0,
                    queue_wait_ms,
                    run_ms = started_at.elapsed().as_millis() as u64,
                    "preload: cancelled",
                );
                0
            }
        };
        Task::DependenciesPreloaded { file_id, count }
    });
    if spawned.is_err() {
        // Unreachable after the capacity check above; a skipped warm-up costs
        // only latency, the demanding analysis computes the caches itself.
        tracing::debug!(file_id = file_id.0, "task pool rejected preload job; skipped");
        state.preload_tokens.remove(&file_id);
    }
}

pub fn handle_did_change(
    state: &mut GlobalState,
    params: DidChangeTextDocumentParams,
) -> Result<()> {
    let _p = tracing::info_span!("handle_did_change", uri = %params.text_document.uri).entered();
    if !is_handled_uri(&params.text_document.uri) {
        tracing::debug!(uri = %params.text_document.uri, "didChange: ignoring non-BSL file");
        return Ok(());
    }

    let uri = params.text_document.uri;
    let version = params.text_document.version;

    tracing::debug!(
        "Document changed: {} (version {}, {} changes)",
        uri,
        version,
        params.content_changes.len()
    );

    let reservation = match state.analysis_host.owner().filter(|o| o.is_worktree()) {
        Some(owner) => {
            if state.mem_docs.get_version(&uri).is_none_or(|current| version <= current) {
                return Ok(());
            }
            match owner.reserve_editor(state.mem_docs.edit_bytes(&uri, &params.content_changes)) {
                Ok(charge) => charge,
                Err(error) => {
                    state.show_error_message(error.to_string());
                    state.shutdown_requested = true;
                    return Ok(());
                }
            }
        }
        None => None,
    };
    if let Err(err) = state.mem_docs.apply_changes(
        &uri,
        params.content_changes,
        state.position_encoding,
        Some(version),
        reservation,
    ) {
        tracing::error!(%uri, error = %err, encoding = ?state.position_encoding, "didChange edit rejected");
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::OutOfMemory)
        {
            state.show_error_message(err.to_string());
            state.shutdown_requested = true;
        }
        return Ok(());
    }

    state.scope_dirty_docs.insert(uri.clone());

    let Ok(_disk_read) = state.prepare_disk_read() else {
        state.metadata_rename.buffers_deferred = true;
        state.enqueue_pending_diagnostics(uri);
        return Ok(());
    };

    if is_excluded_document(state, &uri) {
        return Ok(());
    }

    let text = state
        .mem_docs
        .get(&uri)
        .ok_or_else(|| anyhow::anyhow!("Document not in MemDocs: {}", uri))?;

    if state.analysis_host.is_shared() {
        let file_id = state.vfs_file_for_url(&uri)?;
        if let Some(view) = state.analysis_host.view_mut() {
            view.change(file_id, Arc::from(text.as_str()));
        }
        state.mark_shared_buffers_changed();
        let path = state.vfs.read().file_path(file_id).as_path().to_path_buf();
        let mut vfs = state.vfs.write();
        vfs.set_file_contents(vfs::VfsPath::new(path), Some(Arc::from(text.as_str())));
        let _ = vfs.take_changes();
        drop(vfs);
        state.enqueue_pending_diagnostics(uri);
        return Ok(());
    }

    {
        let vfs_path = vfs::VfsPath::new(
            uri.to_file_path().map_err(|()| anyhow::anyhow!("Not a file URI: {}", uri))?,
        );
        let mut vfs = state.vfs.write();
        vfs.set_file_contents(vfs_path, Some(Arc::from(text.as_str())));
    }

    state.process_changes(!state.vfs_done);

    tracing::debug!("Document updated successfully: {}", uri);

    state.enqueue_pending_diagnostics(uri);

    Ok(())
}

/// didClose of a buffer admitted despite `[source].exclude`: the file leaves analysis again
/// instead of becoming a disk-backed member of the index, which it never was.
fn close_client_named_excluded(state: &mut GlobalState, uri: &Url) {
    let file_id = crate::lsp::file_id(state, uri).ok();
    if let Some(file_id) = file_id {
        if let Some(token) = state.preload_tokens.remove(&file_id) {
            token.cancel();
        }
        // Another spelling of the same file may still be open; its buffer keeps the id
        // and becomes the file's text, the least URI first so hash order cannot choose.
        let held_elsewhere = state
            .open_file_uri_ids
            .iter()
            .filter(|(other, id)| {
                **id == file_id && *other != uri && state.mem_docs.contains(other)
            })
            .map(|(other, _)| other)
            .min()
            .and_then(|other| state.mem_docs.get(other))
            .map(|text| Arc::<str>::from(text.as_str()));
        if let Some(text) = held_elsewhere {
            if let Some(view) = state.analysis_host.view_mut() {
                view.change(file_id, Arc::clone(&text));
            }
            let path = state.vfs.read().file_path(file_id).clone();
            state.vfs.write().set_file_contents(path, Some(text));
            if state.analysis_host.owner().is_none() {
                state.process_changes(!state.vfs_done);
            } else {
                let _ = state.vfs.write().take_changes();
                state.mark_shared_buffers_changed();
            }
        } else {
            state.open_files.remove(&file_id);
            state.open_disk_existing.remove(&file_id);
            if let Some(view) = state.analysis_host.view_mut() {
                view.close(file_id);
            }
            let path = state.vfs.read().file_path(file_id).clone();
            state.vfs.write().set_file_contents(path, None);
            if state.analysis_host.owner().is_none() {
                state.process_changes(!state.vfs_done);
            } else {
                let _ = state.vfs.write().take_changes();
                state.mark_shared_view_changed();
            }
        }
    }
    state.client_named_excluded.remove(uri);
    state.sync_detached_sources();
    state.scope_dirty_docs.remove(uri);
    withdraw_document_diagnostics(state, uri);
    state.mem_docs.remove(uri);
    state.open_file_uri_ids.remove(uri);
}

pub fn handle_did_close(state: &mut GlobalState, params: DidCloseTextDocumentParams) -> Result<()> {
    let _p = tracing::info_span!("handle_did_close", uri = %params.text_document.uri).entered();
    state.pending_opened_after_paused_save.remove(&params.text_document.uri);

    let uri = params.text_document.uri;

    let Ok(_disk_read) = state.prepare_disk_read() else {
        state.metadata_rename.buffers_deferred = true;
        state.mem_docs.remove(&uri);
        state.client_named_excluded.remove(&uri);
        state.scope_dirty_docs.remove(&uri);
        withdraw_document_diagnostics(state, &uri);
        let file_id = state.open_file_uri_ids.get(&uri).copied().or_else(|| {
            uri.to_file_path()
                .ok()
                .and_then(|path| state.vfs.read().file_id(&vfs::VfsPath::new(path)))
        });
        if let Some(file_id) = file_id {
            state.open_file_uri_ids.insert(uri.clone(), file_id);
            if !state.open_file_uri_ids.iter().any(|(other, id)| {
                *id == file_id && *other != uri && state.mem_docs.contains(other)
            }) {
                state.open_files.remove(&file_id);
            }
        }
        return Ok(());
    };

    tracing::debug!("Document closed: {}", uri);

    if state.client_named_excluded.contains(&uri) {
        // Only while the exclusion still covers the path: a reload that lifted it made
        // the file an ordinary member of the project, which closes like any other.
        if path_matches_source_exclusion(state, &uri) {
            close_client_named_excluded(state, &uri);
            return Ok(());
        }
        state.client_named_excluded.remove(&uri);
        state.sync_detached_sources();
    }

    if is_excluded_document(state, &uri) {
        state.scope_dirty_docs.remove(&uri);
        withdraw_document_diagnostics(state, &uri);
        if let Ok(file_id) = crate::lsp::file_id(state, &uri) {
            if state.open_files.contains(&file_id) {
                if let Some(token) = state.preload_tokens.remove(&file_id) {
                    token.cancel();
                }
                let held_elsewhere = state
                    .open_file_uri_ids
                    .iter()
                    .filter(|(other, id)| {
                        **id == file_id && **other != uri && state.mem_docs.contains(other)
                    })
                    .map(|(other, _)| other)
                    .min()
                    .and_then(|other| state.mem_docs.get(other))
                    .map(|text| Arc::<str>::from(text.as_str()));
                if let Some(text) = held_elsewhere {
                    if let Some(view) = state.analysis_host.view_mut() {
                        view.change(file_id, Arc::clone(&text));
                    }
                    let path = state.vfs.read().file_path(file_id).clone();
                    state.vfs.write().set_file_contents(path, Some(text));
                    if state.analysis_host.owner().is_none() {
                        state.process_changes(!state.vfs_done);
                    } else {
                        let _ = state.vfs.write().take_changes();
                        state.mark_shared_buffers_changed();
                    }
                } else {
                    state.open_files.remove(&file_id);
                    if let Some(view) = state.analysis_host.view_mut() {
                        view.close(file_id);
                    }
                    let path = state.vfs.read().file_path(file_id).clone();
                    state.vfs.write().set_file_contents(path, None);
                    if state.analysis_host.owner().is_none() {
                        state.process_changes(!state.vfs_done);
                    } else {
                        let _ = state.vfs.write().take_changes();
                        state.mark_shared_view_changed();
                    }
                }
            }
        }
        state.mem_docs.remove(&uri);
        state.open_file_uri_ids.remove(&uri);
        return Ok(());
    }

    if let Some(owner) = state.analysis_host.owner().cloned() {
        let mut caught_up = false;
        // A shared session keys open documents by canonical path, so another spelling of
        // this file (a symlinked directory) can still hold it open; that buffer then
        // becomes the file's text instead of the file closing under it. With several left,
        // the least URI is taken so the choice does not follow hash order.
        let still_open = crate::lsp::file_id(state, &uri).ok().and_then(|file_id| {
            state
                .open_file_uri_ids
                .iter()
                .filter(|(other, id)| **other != uri && **id == file_id)
                .map(|(other, _)| other)
                .min()
                .and_then(|other| state.mem_docs.get(other))
                .map(|text| (file_id, Arc::<str>::from(text.as_str())))
        });
        if let Some((file_id, text)) = still_open {
            if let Some(view) = state.analysis_host.view_mut() {
                view.change(file_id, text);
            }
        } else if let Ok(file_id) = crate::lsp::file_id(state, &uri) {
            let path = state.vfs.read().file_path(file_id).as_path().to_path_buf();
            if let Some(token) = state.preload_tokens.remove(&file_id) {
                token.cancel();
            }
            state.open_files.remove(&file_id);
            let accepted = match owner.refresh_saved_path(&path) {
                mcp_server::WorkspaceRead::Ready(snapshot) => {
                    caught_up = state.shared_view_seeded && state.analysis_host.catch_up();
                    state.shared_view_seeded
                        && state
                            .analysis_host
                            .view()
                            .is_some_and(|view| view.generation() >= snapshot.generation)
                }
                _ => false,
            };
            if accepted {
                if let Some(view) = state.analysis_host.view_mut() {
                    view.close(file_id);
                }
            } else {
                // A close must not expose a disk revision captured before the save.
                state.analysis_host.take_view();
                state.ensure_shared_view();
                state.vfs_done = false;
                for uri in state.opened_document_uris() {
                    let Ok(remaining) = crate::lsp::file_id(state, &uri) else { continue };
                    if !state.open_files.contains(&remaining) {
                        continue;
                    }
                    let path = state.vfs.read().file_path(remaining).as_path().to_path_buf();
                    if let Some(text) = state.mem_docs.get(&uri) {
                        if let Some(view) = state.analysis_host.view_mut() {
                            view.open(remaining, path, Arc::from(text.as_str()));
                        }
                    }
                }
                if !owner.is_worktree() {
                    owner.request_update();
                }
            }
            let mut vfs = state.vfs.write();
            vfs.set_file_contents(vfs::VfsPath::new(path), None);
            let _ = vfs.take_changes();
        }
        state.scope_dirty_docs.remove(&uri);
        state.mem_docs.remove(&uri);
        state.open_file_uri_ids.remove(&uri);
        state.mark_shared_view_changed();
        if caught_up {
            refresh_after_shared_catch_up(state);
        }
        state.schedule_shared_seed();
        let notification = Notification::new(
            "textDocument/publishDiagnostics".to_string(),
            PublishDiagnosticsParams { uri: uri.clone(), diagnostics: vec![], version: None },
        );
        state.sender.send(notification.into())?;
        return Ok(());
    }

    if let Some(token) = state.diagnostics_tokens.remove(&uri) {
        token.cancel();
    }
    // The buffer (and its unsaved edits) is gone: the disk-derived scope
    // describes the file again.
    state.scope_dirty_docs.remove(&uri);
    match crate::lsp::file_id(state, &uri) {
        Ok(file_id) => {
            if let Some(token) = state.preload_tokens.remove(&file_id) {
                token.cancel();
            }
            state.open_files.remove(&file_id);
            let existed_on_disk = state.open_disk_existing.remove(&file_id);
            // The file is no longer open: drop its editor-buffer overlay and
            // re-key on the on-disk content so its text becomes LRU-evictable
            // (discarding any unsaved edits, which the client also discards).
            // If it isn't readable from disk (e.g. never saved), keep the
            // overlay as a safe fallback rather than leave a dangling revision.
            let vfs_path = state.vfs.read().file_path(file_id).clone();
            let disk = stdx::read_gate::read_unless_paused(vfs_path.as_path());
            if matches!(disk, Ok(None)) {
                // Closed during a source pause: the disk text cannot be read now, and this
                // close produces no watcher event of its own. Ask the loader to re-read the
                // path (it defers until the pause ends), and remember the closed file so its
                // overlay is dropped on resume even when the disk bytes equal the buffer's.
                state.pending_closed_rekeys.push((
                    file_id,
                    vfs_path.as_path().to_path_buf(),
                    !existed_on_disk,
                ));
                if let Some(abs_path) =
                    paths::Utf8PathBuf::from_path_buf(vfs_path.as_path().to_path_buf())
                        .ok()
                        .and_then(|path| paths::AbsPathBuf::try_from(path).ok())
                {
                    state.loader.invalidate(abs_path);
                }
            }
            let disk_bytes = disk.ok().flatten();
            if disk_bytes
                .as_deref()
                .is_some_and(bsl_metadata::source_layout::is_protected_module_bytes)
            {
                let vfs_done = state.vfs_done;
                let path_buf = vfs_path.as_path().to_path_buf();
                if let Some(abs_path) = paths::Utf8PathBuf::from_path_buf(path_buf.clone())
                    .ok()
                    .and_then(|path| paths::AbsPathBuf::try_from(path).ok())
                {
                    if state.skipped_bsl.remove(&abs_path) {
                        state.degraded_files_count = state.skipped_bsl.len();
                    }
                }
                let vfs_changed = state.vfs.write().set_file_contents(vfs_path.clone(), None);
                if vfs_changed {
                    state.process_changes(!vfs_done);
                }
                state.analysis_host.request_cancellation();
                let effects = ide_host_core::apply_source_batch(
                    state.analysis_host.raw_database_mut(),
                    base_db::BSL_SOURCE_ROOT,
                    [ide_host_core::SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(ide_host_core::BatchTextSource::ProtectedBinary),
                    }],
                );
                if vfs_done {
                    if state.project_roots_paused() {
                        state.pending_paused_metadata_substrate.push(path_buf);
                    } else {
                        state.refresh_metadata_substrate(&[path_buf]);
                    }
                    if effects.bsl_source_changed || effects.file_set_changed {
                        for open_uri in state.opened_document_uris() {
                            if open_uri != uri {
                                schedule_diagnostics(state, &open_uri);
                            }
                        }
                    }
                }
            } else if let Some(content) = disk_bytes.and_then(|bytes| String::from_utf8(bytes).ok())
            {
                // Route the disk text through the VFS so its content hash
                // reflects what is actually on disk. Leaving the last editor
                // buffer's hash behind would dedup a later disk-change event
                // whose bytes happen to equal that buffer (e.g. an upstream
                // BOM strip), pointing the recorded revision at content the
                // disk no longer has.
                let vfs_changed = state
                    .vfs
                    .write()
                    .set_file_contents(vfs_path, Some(Arc::from(content.as_str())));
                if vfs_changed {
                    let vfs_done = state.vfs_done;
                    // Only this close's own write can be pending here (every VFS
                    // mutation site drains synchronously on the main loop), and
                    // its outcome is deliberately dropped: this file's change
                    // always reports affecting open documents, but acting on
                    // that would re-analyze every open document on each close
                    // of a BOM-carrying file for a semantic no-op.
                    state.process_changes(!vfs_done);
                } else {
                    // The VFS already holds the disk text (buffer was saved),
                    // so no change event will flip the source; drop the
                    // overlay directly to make the text disk-backed.
                    state.analysis_host.request_cancellation();
                    let db = state.analysis_host.raw_database_mut();
                    ide_host_core::set_file_text_source(
                        db,
                        file_id,
                        ide_host_core::FileTextSource::Disk(&content),
                    );
                }
            }
        }
        Err(e) => {
            tracing::warn!(%uri, error = %e, "didClose: could not resolve file_id for preload cleanup")
        }
    }

    state.mem_docs.remove(&uri);
    state.open_file_uri_ids.remove(&uri);

    let params = PublishDiagnosticsParams { uri: uri.clone(), diagnostics: vec![], version: None };

    let notification = Notification::new("textDocument/publishDiagnostics".to_string(), params);

    state.sender.send(notification.into())?;

    // The file is closed again, so it is eligible for the deferred batch (Stream B):
    // re-arm so the next sweep repopulates its diagnostics from disk-backed text.
    state.mark_workspace_batch_dirty();

    tracing::debug!("Document closed successfully: {}", uri);

    Ok(())
}

pub fn handle_did_save(state: &mut GlobalState, params: DidSaveTextDocumentParams) -> Result<()> {
    let _p = tracing::info_span!("handle_did_save", uri = %params.text_document.uri).entered();

    let uri = params.text_document.uri;

    let Ok(_disk_read) = state.prepare_disk_read() else {
        if let Some(owner) = state.analysis_host.owner() {
            if owner.is_worktree() {
                if let Ok(path) = uri.to_file_path() {
                    if !project_model::is_bsl_source_path(&path)
                        || owner.permits_worktree_document(&path).unwrap_or(false)
                    {
                        owner.notify_changed_path(&path);
                    }
                }
            }
        }
        state.scope_dirty_docs.remove(&uri);
        state.metadata_rename.buffers_deferred = true;
        state.enqueue_pending_diagnostics(uri);
        state.request_scope_rebuild();
        return Ok(());
    };

    if let Some(owner) = state.analysis_host.owner().cloned() {
        let refreshed = uri.to_file_path().ok().is_some_and(|path| {
            if owner.is_worktree()
                && project_model::is_bsl_source_path(&path)
                && !owner.permits_worktree_document(&path).unwrap_or(false)
            {
                return true;
            }
            if project_model::is_bsl_source_path(&path) {
                if owner.is_worktree() {
                    return matches!(
                        owner.refresh_saved_path(&path),
                        mcp_server::WorkspaceRead::Ready(_) | mcp_server::WorkspaceRead::Busy
                    );
                }
                owner.notify_changed_path(&path);
                matches!(owner.refresh_saved_path(&path), mcp_server::WorkspaceRead::Ready(_))
            } else {
                owner.notify_changed_path(&path)
            }
        });
        if !refreshed && !owner.is_worktree() {
            owner.request_update();
        }
        if state.shared_view_seeded && state.analysis_host.catch_up() {
            state.mark_shared_view_changed();
            refresh_after_shared_catch_up(state);
        }
        if state.scope_dirty_docs.remove(&uri) && state.diagnostics_config().scope.is_some() {
            schedule_diagnostics(state, &uri);
        }
        state.request_scope_rebuild();
        state.maybe_spawn_scope_build();
        return Ok(());
    }

    tracing::debug!("Document saved: {}", uri);

    let mut config_reloaded = false;
    if let Ok(path) = uri.to_file_path() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let pending_root = state
                .workspace_root
                .is_none()
                .then(|| state.pending_help_workspace_root.clone())
                .flatten();
            let is_possible_paused_extends = pending_root.is_some()
                && path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("toml") || ext.eq_ignore_ascii_case("json")
                })
                && (state.pending_paused_exclusions_refresh.is_some()
                    || stdx::read_gate::is_paused_fresh(&path));
            let config_input = project_model::is_project_input_file_name(name)
                || state.is_config_extends_path(&path)
                || is_possible_paused_extends;
            if config_input {
                if let Some(root) = pending_root {
                    crate::help_bootstrap::refresh_pending_exclusions(state, &root, Some(&path));
                } else {
                    let paused = stdx::read_gate::is_paused(&path) || state.config_reload_paused();
                    if paused {
                        // The main loop must not wait out a source pause; retry the reload once
                        // the pause covering the project config ends.
                        state.pending_paused_config_reload = true;
                    } else if state.reload_project_config() {
                        config_reloaded = true;
                        for uri in state.opened_document_uris() {
                            schedule_diagnostics(state, &uri);
                        }
                    }
                }
            }
        }
    }

    if config_reloaded {
        // The workspace-diagnostics scope may have changed (or been turned off): drop
        // every file the batch pushed before re-running under the new configuration.
        state.reset_workspace_batch();
    }

    // A save writes new bytes to disk, which can change diagnostics in closed files
    // (directly, or via inter-file dependencies); re-arm the batch. Salsa memoization
    // keeps the re-run cheap — only the changed file and its dependents recompute.
    state.mark_workspace_batch_dirty();

    // The saved bytes moved the disk state the vendor-diff scope was computed
    // against: rebuild it (coalesced), and put the no-longer-dirty document
    // back under the disk-derived filter right away.
    if state.scope_dirty_docs.remove(&uri) && state.diagnostics_config().scope.is_some() {
        schedule_diagnostics(state, &uri);
    }
    state.request_scope_rebuild();
    state.maybe_spawn_scope_build();

    Ok(())
}

pub fn handle_cancel(state: &mut GlobalState, params: lsp_types::CancelParams) -> Result<()> {
    let id = match params.id {
        lsp_types::NumberOrString::Number(n) => lsp_server::RequestId::from(n),
        lsp_types::NumberOrString::String(s) => lsp_server::RequestId::from(s),
    };

    let phase = state.request_lifecycles.get_mut(&id).map(|lifecycle| {
        lifecycle.client_cancelled = true;
        (lifecycle.generation, lifecycle.attempt, lifecycle.phase)
    });
    match phase {
        Some((generation, attempt, crate::global_state::RequestLifecyclePhase::RetryQueued)) => {
            state
                .pending_latency_retries
                .retain(|pending| pending.id != id || pending.generation != generation);
            state.request_lifecycles.remove(&id);
            state.shared_request_stamps.remove(&id);
            if state
                .request_token_owners
                .get(&id)
                .is_some_and(|owner| owner.generation == generation)
            {
                state.request_token_owners.remove(&id);
                state.request_tokens.remove(&id);
            }
            tracing::info!(request_id = ?id, generation, attempt, "cancelled queued LSP retry");
            state.respond(lsp_server::Response::new_err(
                id,
                lsp_server::ErrorCode::RequestCanceled as i32,
                "request cancelled".to_string(),
            ));
        }
        Some((generation, attempt, crate::global_state::RequestLifecyclePhase::Running)) => {
            if let Some(token) = state.request_tokens.get(&id) {
                tracing::info!(request_id = ?id, generation, attempt, "cancelling in-flight LSP request");
                token.cancel();
            }
        }
        None => {
            if let Some(token) = state.request_tokens.get(&id) {
                tracing::debug!(request_id = ?id, "cancelling legacy in-flight request");
                token.cancel();
            } else {
                tracing::debug!(request_id = ?id, "cancel arrived after response (no-op)");
            }
        }
    }
    Ok(())
}

/// Route standard client watcher events through the same loader invalidation path used
/// by the native watcher. The loader decides whether the file is loaded or watch-only;
/// the normal VFS event loop then applies the corresponding source or metadata change.
pub fn handle_did_change_watched_files(
    state: &mut GlobalState,
    params: DidChangeWatchedFilesParams,
) -> Result<()> {
    let roots = state
        .project
        .as_ref()
        .map(|project| {
            let mut roots = project.source_roots();
            roots.extend(project.semantic_dependency_roots());
            roots
        })
        .unwrap_or_default();
    let workspace_root = state.workspace_root.as_deref();
    let owner = state.analysis_host.owner().cloned();
    let mut invalidated = 0usize;
    let mut rejected = 0usize;

    for event in params.changes {
        let Ok(path) = event.uri.to_file_path() else {
            rejected += 1;
            continue;
        };
        let Some(path) = paths::Utf8PathBuf::from_path_buf(path).ok() else {
            rejected += 1;
            continue;
        };
        let Ok(abs_path) = paths::AbsPathBuf::try_from(path) else {
            rejected += 1;
            continue;
        };
        let std_path: &std::path::Path = abs_path.as_path().as_ref();
        let in_source_root = roots.iter().any(|root| std_path.starts_with(root));
        let relevant_source = in_source_root
            && (project_model::is_bsl_source_path(std_path)
                || project_model::is_metadata_path(std_path));
        let relevant_config = workspace_root.is_some_and(|root| {
            std_path.parent() == Some(root)
                && std_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(project_model::is_project_input_file_name)
        }) || state.is_config_extends_path(std_path);
        if !relevant_source && !relevant_config {
            rejected += 1;
            continue;
        }

        // Watcher events can arrive stale or coalesced: only a file that is really gone
        // invalidates the open document's origin, as on the native loader path.
        if event.typ == lsp_types::FileChangeType::DELETED
            && !std_path.exists()
            && project_model::is_bsl_source_path(std_path)
        {
            state.mem_docs.invalidate_identity(&event.uri);
        }

        if let Some(owner) = &owner {
            if owner.notify_changed_path(std_path) {
                invalidated += 1;
            } else {
                rejected += 1;
            }
        } else {
            state.loader.invalidate(abs_path);
            invalidated += 1;
        }
    }

    tracing::info!(invalidated, rejected, "processed client watched-file events");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{unbounded, Receiver};
    use lsp_server::Message;
    use lsp_types::{
        TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
        VersionedTextDocumentIdentifier,
    };
    use parking_lot::Mutex;
    use std::sync::Arc;

    fn create_test_state() -> (GlobalState, Receiver<Message>) {
        let (sender, receiver) = unbounded();
        let mut state = GlobalState::new(sender);

        use base_db::{SourceDatabase, SourceRoot, SourceRootId};
        let db = state.analysis_host.raw_database_mut();
        let source_root_id = SourceRootId(0);
        let file_set = vfs::FileSet::new();
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(source_root_id, source_root);

        // No VFS loader runs in tests, so the `Finished` event that normally
        // flips this flag never arrives; model a fully loaded workspace.
        state.vfs_done = true;

        (state, receiver)
    }

    #[test]
    fn workspace_disk_background_admission_preserves_pending_and_resumes_after_writer() {
        let (mut state, _receiver) = create_test_state();
        state.vfs_done = false;
        let uri = crate::test_uri::file_uri("workspace-disk-background.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".into(),
                    version: 1,
                    text: "Procedure Test() EndProcedure".into(),
                },
            },
        )
        .unwrap();
        state.vfs_done = true;
        state.shared_view_seeded = true;
        state.shared_metadata_warm_pending = true;
        state.foreign_bindings_priming.pending = true;
        let gate = state.workspace_disk_gate();
        let writer = gate.begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        state.start_shared_metadata_warmup();
        state.start_foreign_handler_bindings_priming();
        schedule_diagnostics(&mut state, &uri);
        assert!(state.shared_metadata_warm_pending);
        assert!(!state.shared_metadata_warm_in_flight);
        assert!(state.foreign_bindings_priming.pending);
        assert!(!state.foreign_bindings_priming.in_flight);
        assert!(state.pending_diagnostics_uris.contains(&uri));
        assert!(!state.diagnostics_tokens.contains_key(&uri));
        writer.finish();
        schedule_diagnostics(&mut state, &uri);
        assert!(state.diagnostics_tokens.contains_key(&uri));
        state.start_shared_metadata_warmup();
        assert!(state.shared_metadata_warm_in_flight);
    }

    #[test]
    fn workspace_disk_background_queued_result_rechecks_epoch_and_preserves_retry() {
        let (mut state, receiver) = create_test_state();
        let uri = crate::test_uri::file_uri("workspace-disk-queued.bsl");
        state.mem_docs.insert(uri.clone(), "Procedure Test() EndProcedure".into(), 1);
        state.diagnostics_generation.insert(uri.clone(), 1);
        let read = state.try_disk_read().unwrap();
        let old_epoch = read.epoch();
        drop(read);
        state
            .workspace_disk_gate()
            .begin_write(std::time::Duration::ZERO, &|| false)
            .unwrap()
            .finish();
        let completion = |epoch| Task::DiskReadCompleted {
            epoch,
            task: Box::new(Task::DiagnosticsReady {
                uri: uri.clone(),
                diagnostics: vec![lsp_types::Diagnostic::new_simple(
                    lsp_types::Range::default(),
                    "computed".into(),
                )],
                version: 1,
                generation: 1,
                completed_at: Instant::now(),
            }),
            cancelled: Box::new(Task::DiagnosticsCancelled {
                uri: uri.clone(),
                version: 1,
                generation: 1,
                kind: salsa::Cancelled::Local,
                dispatched: crate::global_state::DispatchStamp::of(
                    state.analysis_host.raw_database(),
                ),
                completed_at: Instant::now(),
            }),
        };
        let stale = completion(old_epoch);
        let current = state.try_disk_read().unwrap().epoch();
        let fresh = completion(current);
        crate::server::handle_task(&mut state, stale).unwrap();
        assert!(state.pending_diagnostics_uris.contains(&uri));
        assert!(receiver.try_recv().is_err());
        crate::server::handle_task(&mut state, fresh).unwrap();
        assert!(
            matches!(receiver.try_recv().unwrap(),Message::Notification(n) if n.method=="textDocument/publishDiagnostics")
        );
        assert!(state
            .workspace_disk_gate()
            .begin_write(std::time::Duration::ZERO, &|| false)
            .is_ok());
    }

    #[test]
    fn workspace_disk_background_deferred_buffers_replay_after_preflight_abort() {
        let (mut state, _receiver) = create_test_state();
        state.vfs_done = false;
        let uri = crate::test_uri::file_uri("workspace-disk-replay.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".into(),
                    version: 1,
                    text: "Procedure Before() EndProcedure".into(),
                },
            },
        )
        .unwrap();
        let file_id = crate::lsp::file_id(&state, &uri).unwrap();
        let writer =
            state.workspace_disk_gate().begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        handle_did_change(
            &mut state,
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "Procedure After() EndProcedure".into(),
                }],
            },
        )
        .unwrap();
        assert!(state.metadata_rename.buffers_deferred);
        assert_eq!(state.mem_docs.get_version(&uri), Some(2));
        writer.finish();
        let _read = state.try_disk_read().unwrap();
        replay_open_documents_after_disk_transaction(&mut state).unwrap();
        assert!(!state.metadata_rename.buffers_deferred);
        assert_eq!(
            &*state.analysis_host.analysis().file_text(file_id),
            "Procedure After() EndProcedure"
        );
        assert_eq!(state.mem_docs.get_version(&uri), Some(2));
    }

    #[test]
    fn workspace_disk_background_deferred_close_replays_disk_without_ghost_overlay() {
        use base_db::SourceDatabase as _;
        let root = stdx::test_temp::tempdir().unwrap();
        let path = root.path().join("Closed.bsl");
        let text = "Procedure Saved() EndProcedure";
        std::fs::write(&path, text).unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        let (mut state, _receiver) = create_test_state();
        state.vfs_done = false;
        handle_did_open(
            &mut state,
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
        let file_id = crate::lsp::file_id(&state, &uri).unwrap();
        let writer =
            state.workspace_disk_gate().begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        assert!(!state.mem_docs.contains(&uri));
        assert!(!state.open_files.contains(&file_id));
        writer.finish();
        let _read = state.try_disk_read().unwrap();
        replay_open_documents_after_disk_transaction(&mut state).unwrap();
        assert!(!state.open_file_uri_ids.contains_key(&uri));
        assert!(state.analysis_host.raw_database().try_file_text_input(file_id).is_none());
        assert_eq!(&*state.analysis_host.analysis().file_text(file_id), text);
        drop(_read);

        // Deferred didClose over a V8-protected file on disk must restore `ProtectedBinary`
        // (never `set_file_revision_from_disk`, which would panic on unmemoized UTF-8 decode).
        let v8_path = root.path().join("Protected.bsl");
        let mut v8 = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
        v8.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        std::fs::write(&v8_path, &v8).unwrap();
        let v8_uri = Url::from_file_path(&v8_path).unwrap();
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: v8_uri.clone(),
                    language_id: "bsl".into(),
                    version: 1,
                    text: text.into(),
                },
            },
        )
        .unwrap();
        let v8_id = crate::lsp::file_id(&state, &v8_uri).unwrap();
        let writer2 =
            state.workspace_disk_gate().begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: v8_uri.clone() },
            },
        )
        .unwrap();
        writer2.finish();
        let _read2 = state.try_disk_read().unwrap();
        replay_open_documents_after_disk_transaction(&mut state).unwrap();
        assert!(state.analysis_host.raw_database().file_is_protected(v8_id));
        assert!(state.analysis_host.raw_database().file_is_unread(v8_id));
        assert_eq!(&*state.analysis_host.analysis().file_text(v8_id), "");
    }

    #[derive(Debug)]
    struct RecordingLoader(Arc<Mutex<Vec<paths::AbsPathBuf>>>);

    impl vfs::loader::Handle for RecordingLoader {
        fn spawn(_sender: vfs::loader::Sender) -> Self
        where
            Self: Sized,
        {
            unreachable!("test injects the loader")
        }

        fn set_config(&mut self, _config: vfs::loader::Config) {}

        fn set_watch_only_files(&mut self, _files: Vec<paths::AbsPathBuf>) {}

        fn invalidate(&mut self, path: paths::AbsPathBuf) {
            self.0.lock().push(path);
        }

        fn load_sync(&mut self, _path: &paths::AbsPath) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn g1_watched_file_notifications_invalidate_only_local_project_inputs() {
        let root = stdx::test_temp::tempdir().unwrap();
        std::fs::write(root.path().join("bsl-analyzer.toml"), "[source]\nroot = \".\"\n").unwrap();
        let invalidated = Arc::new(Mutex::new(Vec::new()));
        let (sender, _receiver) = unbounded();
        let (_loader_sender, loader_receiver) = crossbeam_channel::bounded(4);
        let mut state = GlobalState::with_loader(
            sender,
            Box::new(RecordingLoader(Arc::clone(&invalidated))),
            loader_receiver,
        );
        state.set_workspace_root(root.path().to_path_buf()).expect("valid local project");

        let bsl = root.path().join("New.bsl");
        let deleted_bsl = root.path().join("Deleted.bsl");
        let xml = root.path().join("Catalogs/New.xml");
        let config = root.path().join("bsl-analyzer.toml");
        let env = root.path().join(project_model::PROJECT_ENV_FILE_NAME);
        let outside = root.path().parent().unwrap().join("outside.bsl");
        let remote = Url::parse("https://example.invalid/Remote.bsl").unwrap();
        let uri = |path: &std::path::Path| Url::from_file_path(path).unwrap();
        let open_uri = uri(&bsl);
        state.mem_docs.insert(open_uri.clone(), "Процедура X() КонецПроцедуры".to_owned(), 3);
        let open_identity = state.mem_docs.identity(&open_uri).unwrap();
        let deleted_uri = uri(&deleted_bsl);
        state.mem_docs.insert(
            deleted_uri.clone(),
            "Процедура Deleted() КонецПроцедуры".to_owned(),
            1,
        );
        let deleted_identity = state.mem_docs.identity(&deleted_uri).unwrap();
        let stale_deleted_bsl = root.path().join("StillThere.bsl");
        std::fs::write(&stale_deleted_bsl, "Процедура StillThere() КонецПроцедуры").unwrap();
        let stale_deleted_uri = uri(&stale_deleted_bsl);
        state.mem_docs.insert(
            stale_deleted_uri.clone(),
            "Процедура StillThere() КонецПроцедуры".to_owned(),
            1,
        );
        let stale_deleted_identity = state.mem_docs.identity(&stale_deleted_uri).unwrap();
        handle_did_change_watched_files(
            &mut state,
            DidChangeWatchedFilesParams {
                changes: vec![
                    lsp_types::FileEvent {
                        uri: uri(&bsl),
                        typ: lsp_types::FileChangeType::CREATED,
                    },
                    lsp_types::FileEvent {
                        uri: deleted_uri.clone(),
                        typ: lsp_types::FileChangeType::DELETED,
                    },
                    lsp_types::FileEvent {
                        uri: stale_deleted_uri.clone(),
                        typ: lsp_types::FileChangeType::DELETED,
                    },
                    lsp_types::FileEvent {
                        uri: uri(&xml),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                    lsp_types::FileEvent {
                        uri: uri(&config),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                    lsp_types::FileEvent {
                        uri: uri(&env),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                    lsp_types::FileEvent {
                        uri: uri(&outside),
                        typ: lsp_types::FileChangeType::DELETED,
                    },
                    lsp_types::FileEvent { uri: remote, typ: lsp_types::FileChangeType::CHANGED },
                ],
            },
        )
        .unwrap();

        let paths: Vec<_> =
            invalidated.lock().iter().map(|path| path.as_path().to_path_buf()).collect();
        assert_eq!(paths, vec![bsl, deleted_bsl, stale_deleted_bsl, xml, config, env]);
        assert_eq!(
            state.mem_docs.identity(&stale_deleted_uri),
            Some(stale_deleted_identity),
            "a stale DELETED event for a file still on disk keeps the open document's origin"
        );
        assert_eq!(state.mem_docs.identity(&open_uri), Some(open_identity));
        assert_eq!(state.mem_docs.get(&open_uri).as_deref(), Some("Процедура X() КонецПроцедуры"));
        assert_ne!(state.mem_docs.identity(&deleted_uri), Some(deleted_identity));
        assert_eq!(
            state.mem_docs.get(&deleted_uri).as_deref(),
            Some("Процедура Deleted() КонецПроцедуры"),
            "a watched deletion invalidates outstanding requests but retains the editor buffer"
        );
    }

    #[test]
    fn test_did_open() {
        let (mut state, _receiver) = create_test_state();

        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: crate::test_uri::file_uri("test.bsl"),
                language_id: "bsl".to_string(),
                version: 1,
                text: "Процедура Тест() КонецПроцедуры".to_string(),
            },
        };

        let result = handle_did_open(&mut state, params.clone());
        assert!(result.is_ok());

        assert!(state.mem_docs.contains(&params.text_document.uri));
        assert_eq!(state.mem_docs.get(&params.text_document.uri), Some(params.text_document.text));

        assert_eq!(state.diagnostics_generation.get(&params.text_document.uri).copied(), Some(1));
        assert!(state.diagnostics_tokens.contains_key(&params.text_document.uri));
    }

    /// A standalone state whose exclusions cover `.tmp/Hidden.bsl`, with that file on disk.
    fn excluded_fixture() -> (GlobalState, impl Sized, tempfile::TempDir, std::path::PathBuf, Url) {
        let (mut state, receiver) = create_test_state();
        let dir = stdx::test_temp::tempdir().unwrap();
        let hidden_dir = dir.path().join(".tmp");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        let hidden = hidden_dir.join("Hidden.bsl");
        std::fs::write(&hidden, "Процедура Скрытая() КонецПроцедуры").unwrap();
        let uri = Url::from_file_path(&hidden).unwrap();
        state.source_exclusions = Arc::new(project_model::ExcludedPaths::new([hidden_dir]));
        (state, receiver, dir, hidden, uri)
    }

    fn open_text(state: &mut GlobalState, uri: &Url, text: &str) {
        handle_did_open(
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

    fn close(state: &mut GlobalState, uri: &Url) {
        handle_did_close(
            state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
    }

    #[test]
    fn an_excluded_did_open_deferred_by_the_disk_gate_is_analysed_on_replay() {
        let (mut state, _receiver, _dir, hidden, uri) = excluded_fixture();
        let writer =
            state.workspace_disk_gate().begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        open_text(&mut state, &uri, "Процедура Отложенная() КонецПроцедуры");
        assert!(state.metadata_rename.buffers_deferred);
        assert!(state.client_named_excluded.contains(&uri));
        writer.finish();
        let _read = state.try_disk_read().unwrap();
        replay_open_documents_after_disk_transaction(&mut state).unwrap();
        let file_id = state
            .vfs
            .read()
            .file_id(&vfs::VfsPath::new(hidden))
            .expect("the replay admits the client-named buffer");
        assert!(state.open_files.contains(&file_id));
        assert_eq!(
            &*state.analysis_host.analysis().file_text(file_id),
            "Процедура Отложенная() КонецПроцедуры"
        );
    }

    #[test]
    fn an_excluded_did_close_deferred_by_the_disk_gate_takes_the_file_out_on_replay() {
        let (mut state, _receiver, _dir, _hidden, uri) = excluded_fixture();
        state.vfs_done = false;
        open_text(&mut state, &uri, "Процедура Несохраненная() КонецПроцедуры");
        let file_id = crate::lsp::file_id(&state, &uri).unwrap();
        let writer =
            state.workspace_disk_gate().begin_write(std::time::Duration::ZERO, &|| false).unwrap();
        close(&mut state, &uri);
        writer.finish();
        let _read = state.try_disk_read().unwrap();
        replay_open_documents_after_disk_transaction(&mut state).unwrap();
        assert!(!state.client_named_excluded.contains(&uri));
        assert!(!state.open_files.contains(&file_id));
        assert!(!state.vfs.read().exists(file_id), "the excluded file outlived its buffer");
    }

    #[test]
    fn closing_a_client_named_buffer_after_its_exclusion_was_lifted_keeps_the_file() {
        let (mut state, _receiver, _dir, _hidden, uri) = excluded_fixture();
        open_text(&mut state, &uri, "Процедура Несохраненная() КонецПроцедуры");
        let file_id = crate::lsp::file_id(&state, &uri).unwrap();
        assert!(state.client_named_excluded.contains(&uri));
        // What a reload that drops the exclusion installs.
        state.source_exclusions = Arc::new(project_model::ExcludedPaths::default());
        close(&mut state, &uri);
        assert!(!state.client_named_excluded.contains(&uri));
        assert!(
            state.vfs.read().exists(file_id),
            "a file no longer excluded closes like any member of the project"
        );
    }

    #[test]
    fn a_reload_that_lifts_the_exclusion_makes_an_open_client_named_buffer_a_member() {
        use base_db::SourceDatabase as _;
        let (mut state, _receiver, dir, _hidden, uri) = excluded_fixture();
        let config = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&config, "[source]\nroot = \".\"\nexclude = [\".tmp\"]\n").unwrap();
        state.set_workspace_root(dir.path().to_path_buf()).unwrap();
        open_text(&mut state, &uri, "Процедура Метод() Экспорт\nКонецПроцедуры\n");
        let file_id = crate::lsp::file_id(&state, &uri).unwrap();
        let detached = |state: &GlobalState| {
            let db = state.analysis_host.raw_database();
            db.source_root_input(base_db::BSL_SOURCE_ROOT).root(db).is_detached(file_id)
        };
        assert!(state.client_named_excluded.contains(&uri));
        assert!(detached(&state));

        std::fs::write(&config, "[source]\nroot = \".\"\n").unwrap();
        assert!(state.reload_project_config());
        assert!(
            !state.client_named_excluded.contains(&uri),
            "the exemption outlived the exclusion"
        );
        assert!(!detached(&state), "a file no longer excluded stayed out of the project");
        assert!(state.open_files.contains(&file_id));
    }

    #[test]
    fn did_open_admits_an_excluded_buffer_only_while_the_client_holds_it() {
        let (mut state, _receiver) = create_test_state();
        let dir = stdx::test_temp::tempdir().unwrap();
        let hidden_dir = dir.path().join(".tmp");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        let hidden = hidden_dir.join("Hidden.bsl");
        std::fs::write(&hidden, "Процедура Скрытая() КонецПроцедуры").unwrap();
        let uri = lsp_types::Url::from_file_path(&hidden).unwrap();
        state.source_exclusions =
            std::sync::Arc::new(project_model::ExcludedPaths::new([hidden_dir]));

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_owned(),
                    version: 1,
                    text: "Процедура Несохраненная() КонецПроцедуры".to_owned(),
                },
            },
        )
        .unwrap();

        assert!(state.mem_docs.contains(&uri), "the editor buffer must survive exclusion");
        let file_id = state
            .vfs
            .read()
            .file_id(&vfs::VfsPath::new(hidden.clone()))
            .expect("a client-named document is admitted to the VFS");
        assert!(state.open_files.contains(&file_id));
        assert!(state.diagnostics_tokens.contains_key(&uri));

        handle_did_change(
            &mut state,
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "Процедура ЕщеОдна() КонецПроцедуры".to_owned(),
                }],
            },
        )
        .unwrap();
        assert_eq!(state.mem_docs.get(&uri).as_deref(), Some("Процедура ЕщеОдна() КонецПроцедуры"));
        assert_eq!(
            state.vfs.read().file_id(&vfs::VfsPath::new(hidden.clone())),
            Some(file_id),
            "an edit keeps the identity of the admitted file"
        );

        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        assert!(!state.mem_docs.contains(&uri));
        assert!(!state.scope_dirty_docs.contains(&uri));
        assert!(!state.client_named_excluded.contains(&uri));
        assert!(!state.open_files.contains(&file_id));
        assert!(!state.vfs.read().exists(file_id), "the excluded file outlived its buffer");
        assert!(state.vfs_file_for_url(&uri).is_err(), "the exclusion applies again");
    }

    #[test]
    fn the_exclusion_filter_keeps_only_what_may_be_warmed() {
        let (mut state, _receiver) = create_test_state();
        let dir = stdx::test_temp::tempdir().unwrap();
        let hidden_dir = dir.path().join(".tmp");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        let excluded = hidden_dir.join("Hidden.bsl");
        let included = dir.path().join("Visible.bsl");
        std::fs::write(&excluded, "Процедура Скрытая() КонецПроцедуры").unwrap();
        std::fs::write(&included, "Процедура Видимая() КонецПроцедуры").unwrap();
        state.source_exclusions =
            std::sync::Arc::new(project_model::ExcludedPaths::new([hidden_dir]));
        let (excluded_id, included_id) = {
            let mut vfs = state.vfs.write();
            (
                vfs.alloc_file_id(vfs::VfsPath::new(excluded)),
                vfs.alloc_file_id(vfs::VfsPath::new(included)),
            )
        };
        let never_allocated = vfs::FileId(u32::MAX - 1);

        let filter = state.exclusion_filter();
        assert_eq!(
            filter.retain_included(vec![excluded_id, included_id, never_allocated]),
            vec![included_id],
            "only a file the project still covers may be warmed"
        );
    }

    #[test]
    fn preload_queues_discovery_as_a_cancellable_job() {
        let (mut state, _receiver) = create_test_state();
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Ordinary.bsl");
        std::fs::write(&path, "Процедура Обычная() КонецПроцедуры").unwrap();
        let file_id = state.vfs.write().alloc_file_id(vfs::VfsPath::new(path));

        preload_dependencies(&mut state, file_id);

        assert!(
            state.preload_tokens.contains_key(&file_id),
            "the token must cover discovery too, so a job queued for a file the editor \
             has already moved on from can be cancelled"
        );
    }

    #[cfg(unix)]
    #[test]
    fn did_open_through_an_excluded_symlink_alias_is_recognised_as_excluded() {
        let (mut state, _receiver) = create_test_state();
        let dir = stdx::test_temp::tempdir().unwrap();
        let real = dir.path().join("real");
        let hidden_dir = real.join(".tmp");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let unsaved = alias.join(".tmp/New.bsl");
        assert!(!unsaved.exists(), "the counterexample requires an unsaved new document");
        let uri = lsp_types::Url::from_file_path(&unsaved).unwrap();
        state.source_exclusions =
            std::sync::Arc::new(project_model::ExcludedPaths::new([hidden_dir]));

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_owned(),
                    version: 1,
                    text: "Процедура Новая() КонецПроцедуры".to_owned(),
                },
            },
        )
        .unwrap();

        // The exclusion is recognised through the alias, so the document is admitted as a
        // client-named buffer rather than through an unrecognised second spelling.
        assert!(state.mem_docs.contains(&uri));
        assert!(state.client_named_excluded.contains(&uri));
    }

    #[test]
    fn push_suppressed_when_client_pulls_diagnostics() {
        let (mut state, _receiver) = create_test_state();
        state.pull_diagnostics_active = true;

        let uri = crate::test_uri::file_uri("test.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        // The buffer is tracked, but no push diagnostics were scheduled: the client
        // will pull them instead, so publishing here would double-report.
        assert!(state.mem_docs.contains(&uri), "open buffer must still be tracked");
        assert!(
            !state.diagnostics_tokens.contains_key(&uri),
            "no push diagnostics token when the client pulls"
        );
        assert_eq!(
            state.diagnostics_generation.get(&uri).copied(),
            None,
            "suppressed push must not advance the publish generation"
        );
    }

    #[test]
    fn did_open_before_vfs_done_defers_diagnostics_and_preload() {
        let (mut state, _receiver) = create_test_state();
        state.vfs_done = false;

        let uri = crate::test_uri::file_uri("test.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        // The document is tracked, but no analysis is spawned against the
        // half-loaded workspace: the vfs_done finalize replays it instead.
        assert!(state.mem_docs.contains(&uri));
        assert_eq!(state.diagnostics_generation.get(&uri), None);
        assert!(!state.diagnostics_tokens.contains_key(&uri));
        assert!(state.preload_tokens.is_empty());

        // Once the workspace finishes loading, scheduling works again.
        state.vfs_done = true;
        schedule_diagnostics(&mut state, &uri);
        assert_eq!(state.diagnostics_generation.get(&uri).copied(), Some(1));
        assert!(state.diagnostics_tokens.contains_key(&uri));
    }

    #[test]
    fn did_change_enqueues_pending_diagnostics_deduplicated() {
        let (mut state, _receiver) = create_test_state();

        let uri = crate::test_uri::file_uri("test.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();
        state.pending_diagnostics_uris.clear();

        let change = |version| DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: format!("// v{version}"),
            }],
        };
        handle_did_change(&mut state, change(2)).unwrap();
        handle_did_change(&mut state, change(3)).unwrap();

        assert_eq!(
            state.pending_diagnostics_uris,
            vec![uri],
            "consecutive edits of one document queue a single pending entry"
        );
    }

    #[test]
    fn diagnostics_generation_is_tracked_per_uri() {
        let (mut state, _receiver) = create_test_state();

        let a = crate::test_uri::file_uri("a.bsl");
        let b = crate::test_uri::file_uri("b.bsl");
        for (uri, text) in
            [(&a, "Процедура А() КонецПроцедуры"), (&b, "Процедура Б() КонецПроцедуры")]
        {
            handle_did_open(
                &mut state,
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: uri.clone(),
                        language_id: "bsl".to_string(),
                        version: 1,
                        text: text.to_string(),
                    },
                },
            )
            .unwrap();
        }

        // Each document carries its own generation: opening B must NOT advance A's,
        // otherwise A's in-flight diagnostics task would be discarded as stale and
        // never published (the multi-document refresh bug).
        assert_eq!(state.diagnostics_generation.get(&a).copied(), Some(1));
        assert_eq!(state.diagnostics_generation.get(&b).copied(), Some(1));

        // Re-scheduling A advances only A's generation.
        schedule_diagnostics(&mut state, &a);
        assert_eq!(state.diagnostics_generation.get(&a).copied(), Some(2));
        assert_eq!(state.diagnostics_generation.get(&b).copied(), Some(1));
    }

    #[test]
    fn did_close_drops_overlay_and_re_keys_open_file_to_disk() {
        use base_db::SourceDatabase;

        let tmp = stdx::test_temp::tempdir().expect("tempdir");
        let path = tmp.path().join("mod.bsl");
        std::fs::write(&path, "Процедура НаДиске() КонецПроцедуры").expect("write");

        let (mut state, _receiver) = create_test_state();
        let uri = lsp_types::Url::from_file_path(&path).unwrap();

        // Open with an unsaved edit (buffer differs from disk) → resident overlay.
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Буфер() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.open_files.contains(&file_id), "open file is tracked in open_files");
        {
            let db = state.analysis_host.raw_database_mut();
            assert!(db.try_file_text(file_id).is_some(), "open file keeps a resident overlay");
            assert_eq!(&*db.file_text(file_id), "Процедура Буфер() КонецПроцедуры");
        }

        // Close: the editor buffer is gone, so the file re-keys to its on-disk
        // content (the unsaved edit is discarded) and the overlay is dropped so
        // the text becomes disk-backed / evictable.
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();

        assert!(!state.open_files.contains(&file_id), "closed file is removed from open_files");
        {
            let db = state.analysis_host.raw_database_mut();
            assert!(
                db.try_file_text(file_id).is_none(),
                "closed file overlay is cleared (disk-backed)"
            );
            assert_eq!(&*db.file_text(file_id), "Процедура НаДиске() КонецПроцедуры");
        }
    }

    #[test]
    fn did_close_during_pause_drops_overlay_even_when_buffer_matches_disk() {
        use base_db::SourceDatabase;

        let tmp = stdx::test_temp::tempdir().expect("tempdir");
        let path = tmp.path().join("mod.bsl");
        let disk = "Процедура НаДиске() КонецПроцедуры";
        std::fs::write(&path, disk).expect("write");
        let uri = lsp_types::Url::from_file_path(&path).unwrap();
        let (mut state, _receiver) = create_test_state();
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: disk.to_string(),
                },
            },
        )
        .unwrap();
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.analysis_host.raw_database().try_file_text(file_id).is_some());

        stdx::read_gate::register(tmp.path());
        stdx::read_gate::pause(tmp.path(), std::time::Duration::from_secs(60)).unwrap();
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri } },
        )
        .unwrap();
        stdx::read_gate::resume(tmp.path()).unwrap();
        state.process_changes(false);
        let db = state.analysis_host.raw_database_mut();
        assert!(db.try_file_text(file_id).is_none(), "overlay drops although bytes match disk");
        assert_eq!(&*db.file_text(file_id), disk);
        stdx::read_gate::unregister(tmp.path());
    }

    #[test]
    fn reopen_after_close_restores_editor_overlay_for_bom_file() {
        use base_db::SourceDatabase;

        // On disk the file carries a UTF-8 BOM; the editor strips it from the
        // buffer, so the didOpen text hashes identically to the previous open's
        // VFS content and the VFS dedups the reopen — no change event reaches
        // process_changes.
        let editor_text = "Процедура Тест() КонецПроцедуры";
        let disk_text = format!("\u{FEFF}{editor_text}");

        let tmp = stdx::test_temp::tempdir().expect("tempdir");
        let path = tmp.path().join("mod.bsl");
        std::fs::write(&path, &disk_text).expect("write");

        let (mut state, _receiver) = create_test_state();
        let uri = lsp_types::Url::from_file_path(&path).unwrap();

        let open = |state: &mut GlobalState| {
            handle_did_open(
                state,
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: uri.clone(),
                        language_id: "bsl".to_string(),
                        version: 1,
                        text: editor_text.to_string(),
                    },
                },
            )
            .unwrap();
        };

        open(&mut state);
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert_eq!(&*state.analysis_host.raw_database_mut().file_text(file_id), editor_text);

        // Close re-keys to the disk revision (BOM included).
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        assert_eq!(&*state.analysis_host.raw_database_mut().file_text(file_id), disk_text);

        // Reopen: the buffer must become the overlay again even though the VFS
        // deduped the open. Without the re-pin the file stays disk-backed and
        // every highlight offset is computed over the BOM'd text while positions
        // map through the BOM-less buffer — all ranges shift.
        open(&mut state);
        {
            let db = state.analysis_host.raw_database_mut();
            assert!(
                db.try_file_text(file_id).is_some(),
                "reopened file must hold a resident overlay"
            );
            assert_eq!(&*db.file_text(file_id), editor_text);
        }
    }

    #[test]
    fn disk_change_after_close_is_seen_even_when_bytes_match_last_buffer() {
        use base_db::SourceDatabase;

        // Disk carries a BOM, the editor buffer doesn't. After didClose the VFS
        // must hold the BOM'd disk text — otherwise a later disk change whose
        // bytes equal the last buffer (an upstream BOM strip via git pull)
        // hash-dedups into nothing and the recorded revision points at content
        // the disk no longer has.
        let editor_text = "Процедура Тест() КонецПроцедуры";
        let disk_text = format!("\u{FEFF}{editor_text}");

        let tmp = stdx::test_temp::tempdir().expect("tempdir");
        let path = tmp.path().join("mod.bsl");
        std::fs::write(&path, &disk_text).expect("write");

        let (mut state, _receiver) = create_test_state();
        let uri = lsp_types::Url::from_file_path(&path).unwrap();

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: editor_text.to_string(),
                },
            },
        )
        .unwrap();
        let file_id = state.vfs_file_for_url(&uri).unwrap();

        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        assert_eq!(&*state.analysis_host.raw_database_mut().file_text(file_id), disk_text);

        // git pull rewrites the file to the BOM-less form — byte-identical to
        // the last editor buffer. The watcher delivers the new content.
        std::fs::write(&path, editor_text).expect("rewrite");
        let vfs_path = state.vfs.read().file_path(file_id).clone();
        let changed =
            state.vfs.write().set_file_contents(vfs_path, Some(std::sync::Arc::from(editor_text)));
        assert!(changed, "the watcher event must not dedup against a stale buffer hash");
        state.process_changes(false);

        // The re-keyed revision must match the new disk bytes (a stale revision
        // makes this read panic on the hash check).
        assert_eq!(&*state.analysis_host.raw_database_mut().file_text(file_id), editor_text);
    }

    #[test]
    fn test_did_change() {
        let (mut state, _receiver) = create_test_state();

        let uri = crate::test_uri::file_uri("test.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "old text".to_string(),
                },
            },
        )
        .unwrap();

        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "new text".to_string(),
            }],
        };

        let result = handle_did_change(&mut state, params);
        assert!(result.is_ok());

        assert_eq!(state.mem_docs.get(&uri), Some("new text".to_string()));
    }

    #[test]
    fn test_did_change_uses_negotiated_utf8_encoding() {
        let (mut state, _receiver) = create_test_state();
        state.position_encoding = crate::lsp::PositionEncoding::Utf8;

        let uri = crate::test_uri::file_uri("test.bsl");
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест()\nКонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: Some(lsp_types::Range {
                    start: lsp_types::Position { line: 0, character: 19 },
                    end: lsp_types::Position { line: 0, character: 19 },
                }),
                range_length: Some(0),
                text: "Новая".to_string(),
            }],
        };

        handle_did_change(&mut state, params).unwrap();

        assert_eq!(
            state.mem_docs.get(&uri),
            Some("Процедура НоваяТест()\nКонецПроцедуры".to_string())
        );
    }

    #[test]
    fn handle_cancel_cancels_and_keeps_token() {
        let (mut state, _receiver) = create_test_state();

        let db = state.analysis_host.raw_database().clone();
        let token = db.cancellation_token();
        let id = lsp_server::RequestId::from(123);
        state.request_tokens.insert(id.clone(), token.clone());

        let params = lsp_types::CancelParams { id: lsp_types::NumberOrString::Number(123) };
        handle_cancel(&mut state, params).unwrap();

        assert!(token.is_cancelled(), "token must be cancelled after $/cancelRequest");
        assert!(
            state.request_tokens.contains_key(&id),
            "the entry stays until the worker's RequestResult removes it"
        );
    }

    #[test]
    fn handle_cancel_is_noop_for_unknown_id() {
        let (mut state, _receiver) = create_test_state();

        let params = lsp_types::CancelParams { id: lsp_types::NumberOrString::Number(999) };
        let result = handle_cancel(&mut state, params);
        assert!(result.is_ok());
    }

    #[test]
    fn handle_cancel_supports_string_ids() {
        let (mut state, _receiver) = create_test_state();

        let db = state.analysis_host.raw_database().clone();
        let token = db.cancellation_token();
        let id = lsp_server::RequestId::from("req-abc".to_string());
        state.request_tokens.insert(id.clone(), token.clone());

        let params = lsp_types::CancelParams {
            id: lsp_types::NumberOrString::String("req-abc".to_string()),
        };
        handle_cancel(&mut state, params).unwrap();

        assert!(token.is_cancelled());
        assert!(state.request_tokens.contains_key(&id));
    }

    /// The empty reports published for `uri` since the receiver was last drained.
    fn empty_reports_for(receiver: &Receiver<Message>, uri: &Url) -> usize {
        std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|message| match message {
                Message::Notification(n) if n.method == "textDocument/publishDiagnostics" => {
                    serde_json::from_value::<PublishDiagnosticsParams>(n.params).ok()
                }
                _ => None,
            })
            .filter(|params| &params.uri == uri && params.diagnostics.is_empty())
            .count()
    }

    #[test]
    fn did_open_hands_file_off_from_batch_push() {
        let (mut state, receiver) = create_test_state();
        let uri = crate::test_uri::file_uri("mod.bsl");

        // The deferred batch had pushed diagnostics for this (then closed) file.
        state.batch_pushed.insert(
            uri.clone(),
            crate::global_state::BatchPush { result_id: "h1".to_string(), file_id: None },
        );

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        // Opening it hands ownership to the interactive stream: the batch push is
        // cleared so the two streams never double-report the same file.
        assert!(
            !state.batch_pushed.contains_key(&uri),
            "opening a batch-pushed file must clear its batch entry"
        );
        assert_eq!(
            empty_reports_for(&receiver, &uri),
            0,
            "the batch's report stays until the open document's own report replaces it"
        );
    }

    /// A pulling client gets no pushed report for the open document, so nothing would
    /// replace the batch's: it is cleared on open.
    #[test]
    fn did_open_clears_a_batch_push_a_pulling_client_would_keep() {
        let (mut state, receiver) = create_test_state();
        state.pull_diagnostics_active = true;
        let uri = crate::test_uri::file_uri("mod.bsl");
        state.batch_pushed.insert(
            uri.clone(),
            crate::global_state::BatchPush { result_id: "h1".to_string(), file_id: None },
        );

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        assert!(!state.batch_pushed.contains_key(&uri));
        assert_eq!(empty_reports_for(&receiver, &uri), 1);
    }

    /// The batch may have published a file under another spelling than the one the editor
    /// opens it with; the file it resolved to when published still hands it off, and an
    /// entry for another file stays.
    #[test]
    fn did_open_hands_off_a_batch_push_made_under_another_spelling() {
        let (mut state, receiver) = create_test_state();
        let uri = crate::test_uri::file_uri("mod.bsl");
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        let other_id = state.vfs_file_for_url(&crate::test_uri::file_uri("other.bsl")).unwrap();
        let alias = crate::test_uri::file_uri("alias-of-mod.bsl");
        let unrelated = crate::test_uri::file_uri("unrelated.bsl");
        for (published, file_id) in [(&alias, file_id), (&unrelated, other_id)] {
            state.batch_pushed.insert(
                published.clone(),
                crate::global_state::BatchPush {
                    result_id: "h1".to_string(),
                    file_id: Some(file_id),
                },
            );
        }

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Тест() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();

        assert!(!state.batch_pushed.contains_key(&alias), "the same file's entry is cleared");
        assert!(state.batch_pushed.contains_key(&unrelated), "another file's entry stays");
        assert_eq!(
            empty_reports_for(&receiver, &alias),
            1,
            "nothing replaces a report published under another spelling"
        );
    }

    #[test]
    fn test_did_close() {
        let (mut state, _receiver) = create_test_state();

        let uri = crate::test_uri::file_uri("test.bsl");

        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "test".to_string(),
                },
            },
        )
        .unwrap();

        assert!(state.mem_docs.contains(&uri));

        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();

        assert!(!state.mem_docs.contains(&uri));
    }

    #[test]
    fn cancel_keeps_request_token_until_worker_completes() {
        use salsa::Database as _;

        let (mut state, _receiver) = create_test_state();
        let id = lsp_server::RequestId::from(7);
        let token = state.analysis_host.raw_database().cancellation_token();
        state.request_tokens.insert(id.clone(), token);

        handle_cancel(
            &mut state,
            lsp_types::CancelParams { id: lsp_types::NumberOrString::Number(7) },
        )
        .unwrap();

        // The cancelled worker still owns its db snapshot until it posts its
        // `RequestResult`; dropping the token here would let the quiescence gate
        // green-light an LRU trim that blocks the event loop on that snapshot.
        assert!(
            state.request_tokens.contains_key(&id),
            "cancellation must not unregister the in-flight request"
        );
        assert!(
            !state.interactive_analysis_quiescent(),
            "a cancelled-but-running request must still defer trims"
        );
    }

    /// Schedules the push for the fixture module and waits for its published report.
    fn pushed_self_assign_lines(state: &mut GlobalState, uri: &Url) -> Vec<u32> {
        use crate::diagnostics_baseline::finality_fixture::published_self_assign_lines;

        schedule_diagnostics(state, uri);
        assert!(state.diagnostics_tokens.contains_key(uri), "the push must be scheduled");
        let bound = test_utils::wait::ceiling(std::time::Duration::from_secs(60));
        loop {
            let task = match state.task_pool.receiver.recv_timeout(bound).expect("the push reports")
            {
                crate::global_state::Task::DiskReadCompleted { epoch, task, cancelled } => {
                    if state.workspace_disk_gate().is_current(epoch) {
                        *task
                    } else {
                        *cancelled
                    }
                }
                task => task,
            };
            match task {
                crate::global_state::Task::DiagnosticsReady { uri: ready, diagnostics, .. }
                    if &ready == uri =>
                {
                    return published_self_assign_lines(&diagnostics);
                }
                crate::global_state::Task::DiagnosticsCancelled {
                    uri: cancelled, kind, ..
                } if &cancelled == uri => {
                    panic!("the push was cancelled: {kind:?}")
                }
                _ => continue,
            }
        }
    }

    /// The counterexample on the push: recorded a and b stay hidden and c is published,
    /// for the v1 baseline and both partition policies (`Unsuppressed` shows b and c).
    /// Without recorded entries b and c both show.
    #[test]
    fn finality_scoped_baseline() {
        use crate::diagnostics_baseline::finality_fixture::{Form, Workspace};

        for form in [Form::V1, Form::Set, Form::Unsuppressed] {
            let workspace = Workspace::new(form);
            let uri = workspace.uri();
            let scope = Some(workspace.scope(Some(vec![[3, 4]])));
            let mut state = workspace.state(workspace.snapshot(2), scope.clone(), true);
            let expected = if form == Form::Unsuppressed { vec![3, 4] } else { vec![4] };
            assert_eq!(pushed_self_assign_lines(&mut state, &uri), expected, "{form:?}");

            let mut unrecorded = workspace.state(workspace.snapshot(0), scope, true);
            assert_eq!(pushed_self_assign_lines(&mut unrecorded, &uri), vec![3, 4], "{form:?}");
        }
    }

    /// A clean buffer is pushed cut to the disk-derived hunks, a dirty one whole, both under
    /// the baseline: with a recorded and line 4 in the scope, c against b and c.
    #[test]
    fn finality_file_and_overlay_scope() {
        use crate::diagnostics_baseline::finality_fixture::{Form, Workspace};

        let workspace = Workspace::new(Form::V1);
        let uri = workspace.uri();
        let mut state =
            workspace.state(workspace.snapshot(1), Some(workspace.scope(Some(vec![[4, 4]]))), true);
        assert_eq!(pushed_self_assign_lines(&mut state, &uri), vec![4], "clean buffer");
        state.scope_dirty_docs.insert(uri.clone());
        assert_eq!(pushed_self_assign_lines(&mut state, &uri), vec![3, 4], "dirty buffer");
    }

    /// Without a project root the push applies no baseline, yet still cuts the whole-file
    /// computation to the scope: b and c, never a; without a scope all three.
    #[test]
    fn finality_missing_root_still_projects_scope() {
        use crate::diagnostics_baseline::finality_fixture::{Form, Workspace};

        let workspace = Workspace::new(Form::V1);
        let uri = workspace.uri();
        let mut state =
            workspace.state(workspace.snapshot(2), Some(workspace.scope(Some(vec![[3, 4]]))), true);
        state.workspace_root = None;
        assert_eq!(pushed_self_assign_lines(&mut state, &uri), vec![3, 4]);

        let mut unscoped = workspace.state(workspace.snapshot(2), None, true);
        unscoped.workspace_root = None;
        assert_eq!(pushed_self_assign_lines(&mut unscoped, &uri), vec![2, 3, 4], "control");
    }

    #[test]
    fn did_close_during_a_source_pause_defers_disk_reload_without_waiting() {
        use base_db::SourceDatabase;

        let tmp = stdx::test_temp::tempdir().expect("tempdir");
        let path = tmp.path().join("mod.bsl");
        let disk = "Процедура НаДиске() КонецПроцедуры";
        std::fs::write(&path, disk).expect("write");
        let uri = lsp_types::Url::from_file_path(&path).unwrap();
        let (mut state, _receiver) = create_test_state();
        handle_did_open(
            &mut state,
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Буфер() КонецПроцедуры".to_string(),
                },
            },
        )
        .unwrap();
        let file_id = state.vfs_file_for_url(&uri).unwrap();
        assert!(state.open_files.contains(&file_id));

        stdx::read_gate::register(tmp.path());
        stdx::read_gate::pause(tmp.path(), std::time::Duration::from_secs(60)).unwrap();
        let started = std::time::Instant::now();
        handle_did_close(
            &mut state,
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )
        .unwrap();
        if cfg!(timing_contract) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "main loop must not wait"
            );
        }
        assert!(!state.open_files.contains(&file_id));
        stdx::read_gate::resume(tmp.path()).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let reloaded = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match state.loader_receiver.recv_timeout(left) {
                Ok(vfs::loader::Message::Changed { files }) => {
                    if let Some((_, content)) =
                        files.into_iter().find(|(file, _)| file.as_path() == path.as_path())
                    {
                        break content.expect("the deferred reload carries the disk bytes");
                    }
                }
                Ok(_) => {}
                Err(error) => panic!("no deferred reload arrived: {error:?}"),
            }
        };
        assert_eq!(reloaded.as_slice(), disk.as_bytes());
        let vfs_path = vfs::VfsPath::new(path.clone());
        state.vfs.write().set_file_contents(vfs_path, Some(Arc::from(disk)));
        state.process_changes(false);
        let db = state.analysis_host.raw_database_mut();
        assert!(db.try_file_text(file_id).is_none(), "closed file drops the editor overlay");
        assert_eq!(&*db.file_text(file_id), disk);
        stdx::read_gate::unregister(tmp.path());
    }
}

/// Test helper: disk text of a closed file when no pause covers it. The close handler itself
/// asks the loader to re-read the file instead of waiting out a pause.
#[cfg(test)]
fn disk_text_unless_paused(path: &std::path::Path) -> Option<String> {
    stdx::read_gate::read_unless_paused(path)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

#[cfg(test)]
mod gated_close_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_closed_file_is_read_from_disk_unless_a_source_pause_is_in_force() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let file = dir.path().join("Module.bsl");
        std::fs::write(&file, "text").unwrap();
        stdx::read_gate::register_gate(stdx::read_gate::PauseGate::with_ttl(
            dir.path(),
            Duration::ZERO,
        ));
        assert_eq!(disk_text_unless_paused(&file).as_deref(), Some("text"), "control");

        stdx::read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(disk_text_unless_paused(&file), None, "the overlay stays");
        if cfg!(timing_contract) {
            assert!(started.elapsed() < Duration::from_secs(2), "the main loop never waits");
        }

        stdx::read_gate::resume(dir.path()).unwrap();
        assert_eq!(disk_text_unless_paused(&file).as_deref(), Some("text"));
        stdx::read_gate::unregister(dir.path());
    }
}
