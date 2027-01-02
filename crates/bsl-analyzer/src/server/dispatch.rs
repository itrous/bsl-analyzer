use std::path::PathBuf;

use anyhow::Result;
use lsp_server::{Message, Notification, Request, Response};
use lsp_types::{
    notification::{Exit, Notification as _},
    request::Shutdown,
};

use crate::{
    global_state::GlobalState,
    handlers::{NotificationDispatcher, RequestDispatcher},
};

pub(super) fn handle_lsp_msg(state: &mut GlobalState, msg: Message) -> Result<()> {
    match msg {
        Message::Request(req) => {
            if state.shutdown_requested {
                tracing::warn!("Received request after shutdown: {}", req.method);
                return Ok(());
            }
            handle_request(state, req)?;
        }
        Message::Notification(not) => {
            handle_notification(state, not)?;
        }
        // The server's own requests (refreshes, progress creation) are fire-and-forget: a client
        // that answers them is following the protocol, and only a refusal is worth a warning.
        Message::Response(resp) => match &resp.error {
            Some(error) => tracing::warn!(id = ?resp.id, ?error, "client refused a server request"),
            None => tracing::debug!(id = ?resp.id, "client answered a server request"),
        },
    }
    Ok(())
}

pub(crate) fn handle_vfs_msg(
    state: &mut GlobalState,
    files: Vec<(paths::AbsPathBuf, Option<Vec<u8>>)>,
    sync_to_salsa: bool,
) -> Result<()> {
    use std::sync::Arc;

    const VFS_WRITE_MINI_BATCH: usize = 16;

    let colliding_edt = state.colliding_edt_filter();
    let mut accepted = Vec::with_capacity(files.len());
    let mut evicted_colliding: Vec<(paths::AbsPathBuf, vfs::VfsPath)> = Vec::new();
    let mut protected_updates: Vec<(vfs::VfsPath, Option<ide_host_core::BatchTextSource>)> =
        Vec::new();
    let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
    let mut had_bytes: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (path, contents) in files {
        let std_path: &std::path::Path = path.as_ref();
        // A never-saved document closed during a pause left its overlay as fallback: a
        // loader deletion report must not remove it. Real disk-backed closings are not
        // suppressed, so a genuine watcher deletion still tombstones the file.
        if contents.is_none()
            && state
                .pending_closed_rekeys
                .iter()
                .any(|(_, pending, preserve)| *preserve && pending == std_path)
        {
            continue;
        }
        if contents.is_some() {
            had_bytes.insert(std_path.to_path_buf());
        }
        // Decided by the current exclusions, not by the configuration the loader was
        // running under when it produced the batch: a reload may have narrowed it since.
        if state.is_source_excluded(std_path, &mut resolved) {
            continue;
        }
        let vfs_path = vfs::VfsPath::new(std_path);

        // An open editor buffer is authoritative for unsaved content, so a
        // disk-sourced change here must not clobber its overlay.
        if state.is_open_document_path(std_path, &vfs_path) {
            continue;
        }

        let is_bsl = project_model::is_bsl_source_path(std_path);
        if is_bsl && colliding_edt.is_colliding_resolved(std_path) {
            // If this path was previously admitted (e.g. a symlink alias that used
            // to point at a free BSL file and was retargeted to a colliding EDT body),
            // emit a removal so it leaves VFS and `BSL_SOURCE_ROOT` without marking
            // it as an unreadable `skipped_bsl` file. Non-VFS `ProtectedBinary`/
            // `Unreadable` entries must be removed directly via `protected_updates`.
            let (in_vfs, unread_in_root) = {
                use base_db::SourceDatabase as _;
                let vfs = state.vfs.read();
                match vfs.file_id(&vfs_path) {
                    Some(fid) if vfs.exists(fid) => (true, false),
                    Some(fid) => {
                        let db = state.analysis_host.raw_database();
                        let in_root = db.file_is_unread(fid)
                            && db
                                .source_root_input(base_db::BSL_SOURCE_ROOT)
                                .root(db)
                                .file_set()
                                .path_for_file(&fid)
                                .is_some();
                        (false, in_root)
                    }
                    None => (false, false),
                }
            };
            if in_vfs {
                evicted_colliding.push((path, vfs_path));
            } else if unread_in_root {
                if state.skipped_bsl.remove(&path) {
                    state.degraded_files_count = state.skipped_bsl.len();
                }
                protected_updates.push((vfs_path, None));
            }
            continue;
        }
        if is_bsl
            && contents
                .as_deref()
                .is_some_and(bsl_metadata::source_layout::is_protected_module_bytes)
        {
            // Password-protected 1C V8 binary module (e.g. EDT protected `Module.bsl`):
            // not a degraded/unreadable text file. Drop any stale VFS text and register it
            // directly in Salsa as `ProtectedBinary` after VFS drain.
            if state.skipped_bsl.remove(&path) {
                state.degraded_files_count = state.skipped_bsl.len();
            }
            if state.vfs.read().file_id(&vfs_path).is_some() {
                evicted_colliding.push((path, vfs_path.clone()));
            }
            protected_updates
                .push((vfs_path, Some(ide_host_core::BatchTextSource::ProtectedBinary)));
            continue;
        }
        accepted.push(((path, vfs_path, is_bsl), contents));
    }

    let decoded = crate::loader_decode::decode_files(accepted, !sync_to_salsa);
    let mut converted: Vec<(vfs::VfsPath, Option<Arc<str>>)> =
        Vec::with_capacity(decoded.len() + evicted_colliding.len());
    for (path, vfs_path) in evicted_colliding {
        if state.skipped_bsl.remove(&path) {
            state.degraded_files_count = state.skipped_bsl.len();
        }
        converted.push((vfs_path, None));
    }
    for ((path, vfs_path, is_bsl), contents_str) in decoded {
        let decoded_path: &std::path::Path = path.as_ref();
        // Unreadable bytes for a closed document preserve its overlay, as an ordinary
        // didClose does; an actual deletion (no bytes) is only suppressed above for an
        // unsaved overlay.
        if contents_str.is_none()
            && had_bytes.contains(decoded_path)
            && state.pending_closed_rekeys.iter().any(|(_, pending, _)| pending == decoded_path)
        {
            continue;
        }
        if is_bsl {
            if contents_str.is_none() {
                use base_db::SourceDatabase as _;
                let (was_protected, was_unreadable_in_root) =
                    state.vfs.read().file_id(&vfs_path).map_or((false, false), |fid| {
                        let db = state.analysis_host.raw_database();
                        let protected = db.file_is_protected(fid);
                        let unreadable_in_root =
                            db.try_file_revision_input(fid).is_some_and(|rev| rev.unreadable(db))
                                && db
                                    .source_root_input(base_db::BSL_SOURCE_ROOT)
                                    .root(db)
                                    .file_set()
                                    .path_for_file(&fid)
                                    .is_some();
                        (protected, unreadable_in_root)
                    });
                if was_protected {
                    let next = had_bytes
                        .contains(decoded_path)
                        .then_some(ide_host_core::BatchTextSource::Unreadable);
                    protected_updates.push((vfs_path.clone(), next));
                } else if was_unreadable_in_root && !had_bytes.contains(decoded_path) {
                    protected_updates.push((vfs_path.clone(), None));
                }
            }
            let mutated = if contents_str.is_some() {
                state.skipped_bsl.remove(&path)
            } else if state.skipped_bsl.insert(path.clone()) {
                tracing::warn!(
                    path = %path,
                    "BSL file unreadable by VFS; recorded as skipped",
                );
                true
            } else {
                false
            };
            if mutated {
                state.degraded_files_count = state.skipped_bsl.len();
            }
        }

        converted.push((vfs_path, contents_str));
    }

    for chunk in converted.chunks(VFS_WRITE_MINI_BATCH) {
        let mut vfs = state.vfs.write();
        for (vfs_path, contents_str) in chunk {
            vfs.set_file_contents(vfs_path.clone(), contents_str.clone());
        }
    }

    let apply_protected_updates = |state: &mut GlobalState, refresh_substrate: bool| -> bool {
        if protected_updates.is_empty() {
            return false;
        }
        let mut changes = Vec::with_capacity(protected_updates.len());
        let mut touched_paths = Vec::with_capacity(protected_updates.len());
        {
            let mut vfs = state.vfs.write();
            for (vfs_path, source) in protected_updates {
                touched_paths.push(vfs_path.as_path().to_path_buf());
                match source {
                    Some(source) => {
                        let file_id = vfs.alloc_file_id(vfs_path.clone());
                        changes.push(ide_host_core::SourceBatchChange::Upsert {
                            file_id,
                            path: vfs_path,
                            source: Some(source),
                        });
                    }
                    None => {
                        if let Some(file_id) = vfs.file_id(&vfs_path) {
                            changes.push(ide_host_core::SourceBatchChange::Remove { file_id });
                        }
                    }
                }
            }
        }
        let effects = ide_host_core::apply_source_batch(
            state.analysis_host.raw_database_mut(),
            base_db::BSL_SOURCE_ROOT,
            changes,
        );
        let changed = effects.bsl_source_changed || effects.file_set_changed;
        if refresh_substrate && changed {
            if state.project_roots_paused() {
                state.pending_paused_metadata_substrate.extend(touched_paths);
            } else {
                state.refresh_metadata_substrate(&touched_paths);
            }
        }
        changed
    };

    if !sync_to_salsa {
        // Sample the streaming high-water BEFORE draining: this batch's text was
        // just written to the VFS and prior batches have already drained, so the
        // pending text is ~one loader chunk and RSS is at its per-batch peak.
        let (_pending_files, pending_text_bytes) = state.vfs.read().pending_change_bytes();
        state.boot_peak_text_bytes = state.boot_peak_text_bytes.max(pending_text_bytes as u64);
        if let Some(rss) = crate::smoke::read_rss_bytes() {
            state.boot_peak_rss_bytes = state.boot_peak_rss_bytes.max(rss);
            tracing::debug!(
                rss_mb = rss / (1024 * 1024),
                pending_text_mb = pending_text_bytes / (1024 * 1024),
                "boot load: batch buffered, draining to Salsa"
            );
        }

        // Boot phase: drain THIS batch into Salsa now, suppressing the
        // metadata/config reload (the post-load `init_source_root` +
        // `bootstrap_metadata_substrate` rebuild the source root and metadata
        // substrate once). Closed files are recorded by content revision and
        // their text dropped, so the whole corpus never piles up as resident
        // text in `Vfs::changes` — draining per batch keeps the load-time text
        // high-water at ~one chunk instead of the entire corpus held until a
        // single end-of-load flush.
        state.process_changes(true);
        apply_protected_updates(state, false);
        return Ok(());
    }

    let outcome = state.process_changes(false);
    let protected_changed = apply_protected_updates(state, true);
    // External (non-open) file changes — e.g. a `git pull` touching modules or
    // metadata — invalidate the Salsa cache but do not by themselves re-publish
    // diagnostics for documents the editor already has open. Reschedule those so
    // their diagnostics reflect the new disk state. Open files are filtered out of
    // this batch above (their editor buffer is authoritative), so this fires only
    // for genuine external changes, not for saves of open buffers.
    // A config reload may have changed or disabled the workspace-diagnostics scope. Tear
    // down the batch's published state first — this clears stale pushes even when the new
    // scope is `off`, where `mark_workspace_batch_dirty` below would no-op and leave them
    // lingering — then re-arm below if the feature is still enabled. Mirrors the save path.
    if outcome.config_file_changed || outcome.diagnostics_baseline_changed {
        state.reset_workspace_batch();
    }

    if outcome.config_file_changed || outcome.affects_open_documents || protected_changed {
        tracing::info!(
            config_file_changed = outcome.config_file_changed,
            "external change: scheduling diagnostics refresh for all open documents"
        );
        for uri in state.opened_document_uris() {
            crate::handlers::notification::schedule_diagnostics(state, &uri);
        }
        // A `.bsl`/metadata change on disk (e.g. `git pull`) can alter diagnostics for
        // closed in-scope files too; re-arm the deferred batch so its coverage — not
        // just open documents — reflects the new disk state.
        state.mark_workspace_batch_dirty();
        // The same external batch may be a checkout/pull that moved the git state
        // the vendor-diff scope was computed against.
        state.request_scope_rebuild();
        if outcome.diagnostics_baseline_changed {
            state.request_workspace_diagnostic_refresh();
        }
        // Semantic-tokens requests issued during the reindex were declined or
        // cancelled; ask the client to pull them again, as the initial-load
        // finalize does.
        state.request_semantic_tokens_refresh();
    }

    Ok(())
}

pub(super) fn worktree_error_code(message: &str) -> i32 {
    if message == mcp_server::worktree::LOADING {
        lsp_server::ErrorCode::ContentModified as i32
    } else {
        lsp_server::ErrorCode::RequestFailed as i32
    }
}

/// Check the requested URI before an open-file ID or a filesystem alias can
/// resolve it. A detached tab is read exclusively from its supplied buffer.
fn validate_worktree_request(state: &GlobalState, request: &Request) -> Result<(), String> {
    use lsp_types::request::Request as _;
    let Some(owner) = state.analysis_host.owner() else {
        return Ok(());
    };
    if request.method == Shutdown::METHOD {
        return Ok(());
    }
    owner.validate_worktree_read()?;
    if !owner.is_worktree() {
        return Ok(());
    }
    let uri =
        request.params.pointer("/textDocument/uri").or_else(|| request.params.pointer("/item/uri"));
    if let Some(uri) =
        uri.and_then(|uri| uri.as_str()).and_then(|uri| lsp_types::Url::parse(uri).ok())
    {
        if let Ok(path) = uri.to_file_path() {
            if !state.mem_docs.contains(&uri) && !owner.permits_worktree_document(&path)? {
                return Err("Document is outside the saved worktree".to_owned());
            }
        }
    }
    Ok(())
}

pub(crate) fn handle_request(state: &mut GlobalState, req: Request) -> Result<()> {
    use lsp_types::request::{
        CallHierarchyIncomingCalls, CallHierarchyOutgoingCalls, CallHierarchyPrepare,
        CodeActionRequest, Completion, DocumentDiagnosticRequest, DocumentHighlightRequest,
        DocumentSymbolRequest, FoldingRangeRequest, Formatting, GotoDefinition, GotoTypeDefinition,
        HoverRequest, InlayHintRequest, OnTypeFormatting, PrepareRenameRequest, RangeFormatting,
        References, Rename, Request as _, SelectionRangeRequest, SemanticTokensFullRequest,
        SignatureHelpRequest, WorkspaceDiagnosticRequest, WorkspaceSymbolRequest,
    };

    tracing::info!("INCOMING REQUEST: method={} id={:?}", req.method, req.id);

    if let Err(message) = validate_worktree_request(state, &req) {
        let code = worktree_error_code(&message);
        state.respond(Response::new_err(req.id, code, message));
        return Ok(());
    }

    if crate::metadata_rename::runtime::is_request(&req.method) {
        return crate::metadata_rename::runtime::handle_request(state, req);
    }
    if state.workspace_disk_gate().is_frozen() && req.method != "shutdown" {
        state.respond(lsp_server::Response::new_err(
            req.id,
            lsp_server::ErrorCode::RequestFailed as i32,
            "metadata rename commit is in progress".into(),
        ));
        return Ok(());
    }

    // A whole-workspace sweep can run for minutes; keep at most one in-flight so several do not
    // monopolize the shared latency pool and starve interactive requests. A newer sweep cancels
    // the previous one's token, which unwinds it (via Salsa) and frees its worker.
    let workspace_diagnostic_id =
        (req.method == WorkspaceDiagnosticRequest::METHOD).then(|| req.id.clone());
    if workspace_diagnostic_id.is_some() {
        if let Some(prev) = state.active_workspace_diagnostic.take() {
            if let Some(token) = state.request_tokens.get(&prev) {
                tracing::info!(prev_id = ?prev, "superseding previous workspace/diagnostic sweep");
                token.cancel();
            }
        }
    }

    if state.vfs_done && req.method == CallHierarchyPrepare::METHOD {
        state.call_hierarchy_index.ensure();
    }

    RequestDispatcher { req: Some(req), global_state: state }
        .on_sync_mut::<Shutdown>(|state, ()| {
            if !crate::metadata_rename::runtime::request_shutdown(state) {
                state.shutdown_requested = true;
            }
            Ok(())
        })
        .on_retryable_latency::<GotoDefinition>(crate::handlers::handle_goto_definition)
        .on_retryable_latency::<GotoTypeDefinition>(crate::handlers::handle_type_definition)
        .on_latency::<References>(crate::handlers::handle_find_references)
        .on_latency::<PrepareRenameRequest>(crate::handlers::handle_prepare_rename)
        .on_latency::<Rename>(crate::handlers::handle_rename)
        .on_latency::<CallHierarchyPrepare>(crate::handlers::handle_prepare_call_hierarchy)
        .on_waiting_latency::<CallHierarchyIncomingCalls>(
            crate::handlers::handle_call_hierarchy_incoming,
        )
        .on_latency::<CallHierarchyOutgoingCalls>(crate::handlers::handle_call_hierarchy_outgoing)
        .on_latency::<InlayHintRequest>(crate::handlers::handle_inlay_hint)
        .on_latency::<WorkspaceSymbolRequest>(crate::handlers::handle_workspace_symbol)
        .on_syntax_latency::<SelectionRangeRequest>(crate::handlers::handle_selection_range)
        .on_latency::<DocumentHighlightRequest>(crate::handlers::handle_document_highlight)
        .on_syntax_latency::<FoldingRangeRequest>(crate::handlers::handle_folding_range)
        .on_retryable_latency::<HoverRequest>(crate::handlers::handle_hover)
        .on_retryable_latency::<Completion>(crate::handlers::handle_completion)
        .on_latency::<SemanticTokensFullRequest>(crate::handlers::handle_semantic_tokens_full)
        .on_syntax_latency::<DocumentSymbolRequest>(crate::handlers::handle_document_symbol)
        .on_latency::<CodeActionRequest>(crate::handlers::handle_code_action)
        .on_latency::<DocumentDiagnosticRequest>(crate::handlers::handle_document_diagnostic)
        .on_latency::<WorkspaceDiagnosticRequest>(crate::handlers::handle_workspace_diagnostic)
        .on_latency::<SignatureHelpRequest>(crate::handlers::handle_signature_help)
        .on_sync::<Formatting>(crate::handlers::handle_formatting)
        .on_sync::<RangeFormatting>(crate::handlers::handle_range_formatting)
        .on_sync::<OnTypeFormatting>(crate::handlers::handle_on_type_formatting)
        .finish();

    // Record the now-dispatched sweep as the active one (its token was registered by
    // `on_latency`), so the next sweep can supersede it. A declined request leaves a stale id
    // whose token lookup simply misses — harmless.
    if let Some(id) = workspace_diagnostic_id {
        state.active_workspace_diagnostic = Some(id);
    }

    Ok(())
}

pub(crate) fn handle_notification(state: &mut GlobalState, not: Notification) -> Result<()> {
    use lsp_types::notification::{
        Cancel, DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument,
        DidOpenTextDocument, DidSaveTextDocument,
    };

    crate::metadata_rename::runtime::observe_notification(state, &not);
    let observed = matches!(
        not.method.as_str(),
        "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose"
    )
    .then(|| {
        not.params
            .pointer("/textDocument/uri")
            .and_then(serde_json::Value::as_str)
            .and_then(|uri| lsp_types::Url::parse(uri).ok())
            .map(|uri| (not.method.clone(), uri))
    })
    .flatten();
    if not.method == Exit::METHOD {
        tracing::info!("Received exit notification");
        if !crate::metadata_rename::runtime::request_shutdown(state) {
            state.shutdown_requested = true;
        }
        return Ok(());
    }

    NotificationDispatcher { not: Some(not), global_state: state }
        .on_sync_mut::<DidOpenTextDocument>(crate::handlers::handle_did_open)?
        .on_sync_mut::<DidChangeTextDocument>(crate::handlers::handle_did_change)?
        .on_sync_mut::<DidCloseTextDocument>(crate::handlers::handle_did_close)?
        .on_sync_mut::<DidSaveTextDocument>(crate::handlers::handle_did_save)?
        .on_sync_mut::<DidChangeWatchedFiles>(crate::handlers::handle_did_change_watched_files)?
        .on_sync_mut::<Cancel>(crate::handlers::handle_cancel)?
        .finish();

    if let Some((method, uri)) = observed {
        crate::metadata_rename::runtime::observe_document_change(state, &method, &uri);
    }

    Ok(())
}
