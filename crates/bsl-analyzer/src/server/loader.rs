use anyhow::Result;

use super::dispatch::handle_vfs_msg;
use crate::{global_state::GlobalState, lsp::Progress};

pub(crate) fn finish_metadata_rename(
    state: &mut GlobalState,
    completion: crate::metadata_rename::runtime::Completion,
) -> Result<()> {
    let needs_pause_wait = crate::metadata_rename::runtime::completion_needs_disk(&completion)
        || state.metadata_rename.buffers_deferred;
    if state.config_reload_paused() && needs_pause_wait {
        state.pending_paused_metadata_rename_completion = Some(completion);
        return Ok(());
    }
    finish_metadata_rename_now(state, completion)
}

fn finish_metadata_rename_now(
    state: &mut GlobalState,
    completion: crate::metadata_rename::runtime::Completion,
) -> Result<()> {
    crate::metadata_rename::runtime::finish(state, completion)?;
    if std::mem::take(&mut state.metadata_rename.needs_rescan) {
        if state.project_roots_paused() {
            state.pending_paused_metadata_rename_rescan = true;
        } else {
            if std::mem::take(&mut state.pending_paused_rescan) {
                state.prune_missing_closed_files();
            }
            if let Some(root) = state.workspace_root.clone() {
                state.set_workspace_root(root)?;
                state.metadata_rename.rescan_version = Some(state.vfs_progress_config_version);
            }
        }
    }
    Ok(())
}

pub(super) fn flush_paused_metadata_rename_completion(state: &mut GlobalState) -> Result<()> {
    if state.pending_paused_metadata_rename_completion.is_none() || state.config_reload_paused() {
        return Ok(());
    }
    if let Some(completion) = state.pending_paused_metadata_rename_completion.take() {
        finish_metadata_rename_now(state, completion)?;
    }
    Ok(())
}

pub(crate) fn handle_loader_msg(
    state: &mut GlobalState,
    mut msg: vfs::loader::Message,
) -> Result<()> {
    if state.metadata_rename.committing() {
        state.metadata_rename.needs_rescan = true;
        if matches!(msg, vfs::loader::Message::RescanRequired) {
            state.pending_paused_rescan = true;
        }
        return Ok(());
    }
    let mut transaction_scan_finished = false;
    if let Some(version) = state.metadata_rename.rescan_version {
        msg = crate::metadata_rename::runtime::refresh_loader(msg);
        if matches!(&msg, vfs::loader::Message::Progress {
            n_done: vfs::loader::LoadingProgress::Finished, config_version, ..
        } if *config_version == version)
        {
            transaction_scan_finished = true;
        }
    }
    match msg {
        vfs::loader::Message::Progress { n_total, n_done, config_version: _, dir: _ } => {
            use vfs::loader::LoadingProgress;
            match n_done {
                LoadingProgress::Finished => {
                    if state.project_roots_paused() {
                        state.pending_paused_load_finish = Some(transaction_scan_finished);
                        return Ok(());
                    }
                    finalize_vfs_load(state)?;
                    // Deferred batches must be refreshed while the transaction's
                    // rescan_version is still live, before publication finishes.
                    flush_paused_vfs_events(state)?;
                }
                LoadingProgress::Scanning => {
                    tracing::info!("VFS scanning workspace...");
                    state.report_progress(
                        "Loading",
                        Progress::Begin,
                        Some("Scanning workspace...".into()),
                        None,
                    );
                }
                LoadingProgress::Started => {
                    tracing::info!("VFS loading started: {} files", n_total);
                    state.report_progress(
                        "Loading",
                        Progress::Report,
                        Some(format!("Loading {} files...", n_total)),
                        Some(0.0),
                    );
                }
                LoadingProgress::Progress(done) => {
                    tracing::debug!(done, n_total, "VFS loading progress");
                    let fraction = Progress::fraction(done, n_total);
                    state.report_progress(
                        "Loading",
                        Progress::Report,
                        Some(format!("{}/{}", done, n_total)),
                        Some(fraction),
                    );
                }
            }
        }
        vfs::loader::Message::Loaded { files } => {
            if defer_loader_event(state, files.iter().map(|(path, _)| path)) {
                state
                    .pending_vfs_events
                    .push(crate::global_state::PendingVfsEvent::Loader { changed: false, files });
                return Ok(());
            }
            let count = files.len();
            handle_vfs_msg(state, files, state.vfs_done)?;
            tracing::debug!(count, vfs_done = state.vfs_done, "streamed VFS batch");
        }
        vfs::loader::Message::Changed { files } => {
            if defer_loader_event(state, files.iter().map(|(path, _)| path)) {
                state
                    .pending_vfs_events
                    .push(crate::global_state::PendingVfsEvent::Loader { changed: true, files });
                return Ok(());
            }
            process_changed_files(state, files)?;
        }
        vfs::loader::Message::WatchOnly { files } => {
            // A WatchOnly consumer refreshes metadata by reading the XML synchronously on
            // the LSP loop. Under a source pause hold the batch until the paths open again.
            if files.iter().any(|path| {
                let plain: &std::path::Path = path.as_ref();
                stdx::read_gate::is_paused(plain)
            }) {
                state.pending_paused_watch_only.extend(files);
                return Ok(());
            }
            process_watch_only(state, files)?;
        }
        vfs::loader::Message::RemovedRecursive { paths } => {
            if defer_loader_event(state, paths.iter()) {
                state.pending_vfs_events.push(crate::global_state::PendingVfsEvent::Removed(paths));
                return Ok(());
            }
            process_removed_recursive(state, paths);
        }
        vfs::loader::Message::RescanRequired => {
            handle_rescan_required(state)?;
        }
    }
    if transaction_scan_finished {
        finish_metadata_rename_scan(state)?;
    }
    Ok(())
}

fn process_changed_files(
    state: &mut GlobalState,
    files: Vec<(paths::AbsPathBuf, Option<Vec<u8>>)>,
) -> Result<()> {
    for (path, contents) in &files {
        let path: &std::path::Path = path.as_ref();
        if contents.is_none() && !path.exists() && project_model::is_bsl_source_path(path) {
            let file_id = state.vfs.read().file_id(&vfs::VfsPath::new(path.to_path_buf()));
            let mut invalidated_uris: Vec<_> = file_id
                .into_iter()
                .flat_map(|file_id| {
                    state
                        .open_file_uri_ids
                        .iter()
                        .filter(move |&(_, &open_file_id)| open_file_id == file_id)
                        .map(|(uri, _)| uri.clone())
                })
                .collect();
            if let Ok(uri) = lsp_types::Url::from_file_path(path) {
                invalidated_uris.push(uri);
            }
            invalidated_uris.sort_unstable();
            invalidated_uris.dedup();
            for uri in invalidated_uris {
                state.mem_docs.invalidate_identity(&uri);
            }
        }
    }
    let count = files.len();
    handle_vfs_msg(state, files, state.vfs_done)?;
    tracing::debug!(count, vfs_done = state.vfs_done, "streamed VFS batch");
    Ok(())
}

fn defer_loader_event<'a>(
    state: &GlobalState,
    paths: impl Iterator<Item = &'a paths::AbsPathBuf>,
) -> bool {
    if state.pending_paused_load_finish.is_some() {
        return true;
    }
    let paths: Vec<&paths::AbsPathBuf> = paths.collect();
    if paths.iter().any(|path| {
        let plain: &std::path::Path = path.as_ref();
        stdx::read_gate::is_paused(plain)
    }) {
        return true;
    }
    // Only a path overlapping an already queued event needs ordering behind it; unrelated
    // loader batches keep streaming while a paused batch waits for the finalize flush.
    paths.iter().any(|path| {
        let path: &std::path::Path = path.as_ref();
        let overlaps = |other: &std::path::Path| path.starts_with(other) || other.starts_with(path);
        state.pending_vfs_events.iter().any(|event| match event {
            crate::global_state::PendingVfsEvent::Removed(old) => {
                old.iter().any(|old| overlaps(old.as_ref()))
            }
            crate::global_state::PendingVfsEvent::Loader { files, .. } => {
                files.iter().any(|(old, _)| overlaps(old.as_ref()))
            }
        })
    })
}

/// Process queued loader events in their arrival order once the load finished. One paused
/// event holds the queue so a later removal cannot overtake an earlier change (or the
/// reverse) for the same tree.
pub(super) fn flush_paused_vfs_events(state: &mut GlobalState) -> Result<()> {
    if !state.vfs_done || state.pending_vfs_events.is_empty() {
        return Ok(());
    }
    let events = std::mem::take(&mut state.pending_vfs_events);
    let mut retry = Vec::new();
    let mut blocked = false;
    for event in events {
        if blocked {
            retry.push(event);
            continue;
        }
        match event {
            crate::global_state::PendingVfsEvent::Removed(paths) => {
                let ready = paths.iter().all(|path| {
                    let plain: &std::path::Path = path.as_ref();
                    !stdx::read_gate::is_paused(plain)
                });
                if ready {
                    process_removed_recursive(state, paths);
                } else {
                    blocked = true;
                    retry.push(crate::global_state::PendingVfsEvent::Removed(paths));
                }
            }
            crate::global_state::PendingVfsEvent::Loader { changed, mut files } => {
                let ready = files.iter().all(|(path, _)| {
                    let plain: &std::path::Path = path.as_ref();
                    !stdx::read_gate::is_paused(plain)
                });
                if !ready {
                    blocked = true;
                    retry.push(crate::global_state::PendingVfsEvent::Loader { changed, files });
                    continue;
                }
                if state.metadata_rename.rescan_version.is_some() {
                    let message = if changed {
                        vfs::loader::Message::Changed { files }
                    } else {
                        vfs::loader::Message::Loaded { files }
                    };
                    files = match crate::metadata_rename::runtime::refresh_loader(message) {
                        vfs::loader::Message::Changed { files }
                        | vfs::loader::Message::Loaded { files } => files,
                        _ => unreachable!("refresh_loader preserves loader batch variant"),
                    };
                }
                if changed {
                    process_changed_files(state, files)?;
                } else {
                    let count = files.len();
                    handle_vfs_msg(state, files, state.vfs_done)?;
                    tracing::debug!(count, vfs_done = state.vfs_done, "streamed VFS batch");
                }
            }
        }
    }
    if !retry.is_empty() {
        retry.extend(std::mem::take(&mut state.pending_vfs_events));
        state.pending_vfs_events = retry;
    }
    Ok(())
}

#[allow(
    dead_code,
    reason = "standalone entry point kept for tests and callers that flush removal batches on their own"
)]
fn flush_paused_removed_recursive(state: &mut GlobalState) {
    let _ = flush_paused_vfs_events(state);
}

pub(super) fn flush_paused_metadata_substrate(state: &mut GlobalState) {
    if state.pending_paused_metadata_substrate.is_empty() || state.project_roots_paused() {
        return;
    }
    let paths = std::mem::take(&mut state.pending_paused_metadata_substrate);
    if state.refresh_metadata_substrate(&paths) {
        for uri in state.opened_document_uris() {
            crate::handlers::notification::schedule_diagnostics(state, &uri);
        }
        state.request_semantic_tokens_refresh();
    }
}

fn finish_metadata_rename_scan(state: &mut GlobalState) -> Result<()> {
    state.metadata_rename.rescan_version = None;
    crate::handlers::notification::replay_open_documents_after_disk_transaction(state)?;
    if let Some(writer) = state.metadata_rename.writer.take() {
        if let Err(error) = crate::metadata_rename::runtime::finish_publication(state, writer) {
            if let Some(response) = state.metadata_rename.pending_response.take() {
                state.respond(lsp_server::Response::new_err(
                    response.id,
                    lsp_server::ErrorCode::RequestFailed as i32,
                    format!("recovery_required: {error}"),
                ));
            }
        }
    }
    if let Some(response) = state.metadata_rename.pending_response.take() {
        state.respond(response);
    }
    crate::handlers::notification::refresh_after_shared_catch_up(state);
    Ok(())
}

/// Documents opened during the load had their dependency preload and diagnostics
/// deferred, and their semantic tokens declined; replay all three now that
/// `vfs_done` is set.
pub(crate) fn replay_documents_opened_during_the_load(state: &mut GlobalState) {
    for uri in state.mem_docs.uris() {
        if let Ok(file_id) = state.vfs_file_for_url(&uri) {
            crate::handlers::notification::preload_dependencies(state, file_id);
        }
        crate::handlers::notification::schedule_diagnostics(state, &uri);
    }
    state.request_semantic_tokens_refresh();
}

fn finalize_vfs_load(state: &mut GlobalState) -> Result<()> {
    let finalize_start = std::time::Instant::now();
    tracing::info!("VFS loading complete");

    // Boot-phase memory breakdown. Source batches were drained
    // into Salsa incrementally as they streamed, so the text
    // high-water (`boot_peak_text_bytes`) stayed near one loader
    // chunk and this final `process_changes` is a near no-op; the
    // remaining resident growth is the metadata substrate.
    let mb = |b: u64| b / (1024 * 1024);
    let rss_peak = state.boot_peak_rss_bytes;
    let text_high_water = state.boot_peak_text_bytes;

    state.process_changes(true);
    let rss_after_load = crate::smoke::read_rss_bytes().unwrap_or(0);

    // Refresh layout signature & colliding EDT filter right before publishing
    // `BSL_SOURCE_ROOT` and bootstrapping the metadata substrate so markers that
    // appeared during the initial scan take effect consistently across both.
    if !state.project_roots_paused()
        && (!state.root_layout_signature_changed() || !state.reload_project_config())
    {
        state.refresh_root_layout_signature();
    }
    let root_start = std::time::Instant::now();
    state.init_source_root();
    let root_elapsed = root_start.elapsed();
    let bootstrap_start = std::time::Instant::now();
    // Reopen the whole-config loader gate closed at
    // `set_workspace_root`: the bootstrap and warm-up below run
    // against the now-complete workspace, and the input flip
    // invalidates anything resolved against the boot-window stub.
    state.analysis_host.raw_database_mut().set_workspace_load_complete(true);
    state.bootstrap_metadata_substrate();
    let bootstrap_elapsed = bootstrap_start.elapsed();
    let rss_after_substrate = crate::smoke::read_rss_bytes().unwrap_or(0);

    state.report_progress(
        "Loading",
        Progress::Report,
        Some("Loading metadata...".into()),
        Some(0.95),
    );
    let warm_start = std::time::Instant::now();
    state.warm_metadata_cache();
    let rss_steady = crate::smoke::read_rss_bytes().unwrap_or(0);

    tracing::info!(
        source_root_ms = root_elapsed.as_millis() as u64,
        substrate_ms = bootstrap_elapsed.as_millis() as u64,
        metadata_warm_ms = warm_start.elapsed().as_millis() as u64,
        rss_after_substrate_mb = mb(rss_after_substrate),
        rss_peak_mb = mb(rss_peak),
        rss_after_load_mb = mb(rss_after_load),
        rss_steady_mb = mb(rss_steady),
        text_high_water_mb = mb(text_high_water),
        metadata_resident_mb = mb(rss_steady.saturating_sub(rss_after_load)),
        "boot memory profile: source text drained incrementally during load",
    );

    state.degraded_files_count = state.skipped_bsl.len();
    let extra_violations = state.assert_total_vfs_invariant();
    if extra_violations > 0 {
        tracing::error!(
            extra_violations,
            "total-VFS invariant violated unexpectedly — B1/B2-A missed a path",
        );
    }
    if state.degraded_files_count > 0 {
        tracing::warn!(
            degraded = state.degraded_files_count,
            "{} BSL paths skipped (unreadable or non-UTF-8)",
            state.degraded_files_count,
        );
    }

    state.vfs_done = true;
    state.report_progress("Loading", Progress::End, Some("Done".into()), Some(1.0));

    // Started before the open documents are scheduled, so a form module
    // opened right after the load does not build the fold on its own worker.
    state.prime_foreign_handler_bindings();

    replay_documents_opened_during_the_load(state);
    // Diagnostics for closed files only become available now; nudge a pull-capable
    // client to re-pull the open document (workspace pull stays unadvertised so a
    // long-poll client does not stall the open file behind a whole-workspace sweep).
    state.request_workspace_diagnostic_refresh();
    // Whole-project coverage for closed files ships as a deferred push batch
    // (Stream B), started off the critical path now that analysis is ready.
    state.mark_workspace_batch_dirty();

    tracing::info!(
        elapsed_ms = finalize_start.elapsed().as_millis() as u64,
        "vfs_done finalize complete (process_changes + init_source_root + warm_metadata)",
    );
    Ok(())
}

pub(super) fn flush_paused_config_reload(state: &mut GlobalState) -> Result<()> {
    if !state.pending_paused_config_reload {
        return Ok(());
    }
    if state.config_reload_paused() || state.has_unreadable_source_root() {
        return Ok(());
    }
    state.pending_paused_config_reload = false;
    if state.reload_project_config() {
        state.supersede_call_hierarchy_index(base_db::SourceRootId(0));
        state.reset_workspace_batch();
        for uri in state.opened_document_uris() {
            crate::handlers::notification::schedule_diagnostics(state, &uri);
        }
    }
    Ok(())
}

fn handle_rescan_required(state: &mut GlobalState) -> Result<()> {
    if state.config_reload_paused() || state.pending_paused_load_finish.is_some() {
        state.pending_paused_rescan = true;
        return Ok(());
    }
    run_rescan_required(state)
}

pub(super) fn flush_paused_rescan(state: &mut GlobalState) -> Result<()> {
    if !state.pending_paused_rescan
        || state.config_reload_paused()
        || state.pending_paused_load_finish.is_some()
        || state.metadata_rename.committing()
    {
        return Ok(());
    }
    state.pending_paused_rescan = false;
    run_rescan_required(state)
}

fn has_unloaded_non_utf8_project_config(state: &GlobalState) -> bool {
    let Some(root) = state.workspace_root.as_deref() else { return false };
    let vfs = state.vfs.read();
    project_model::PROJECT_INPUT_FILE_NAMES.iter().any(|name| {
        let cfg_path = root.join(name);
        if !cfg_path.is_file() {
            return false;
        }
        let already_in_vfs =
            vfs.file_id(&vfs::VfsPath::new(&cfg_path)).is_some_and(|id| vfs.exists(id));
        if already_in_vfs {
            return false;
        }
        match stdx::read_gate::read_unless_paused(&cfg_path) {
            Ok(Some(bytes)) => std::str::from_utf8(&bytes).is_err(),
            Ok(None) => false,
            Err(_) => true,
        }
    })
}

fn run_rescan_required(state: &mut GlobalState) -> Result<()> {
    let version_before = state.vfs_progress_config_version;
    let reload_attempts_before = state.config_reload_attempts;
    let pruned = state.prune_missing_closed_files();
    let config_reload_attempted = state.config_reload_attempts != reload_attempts_before;
    let mut reloaded = state.vfs_progress_config_version != version_before;
    if !reloaded {
        if state.project.is_some() {
            if !config_reload_attempted
                && !state.has_unreadable_source_root()
                && (state.pending_paused_config_reload
                    || state.root_layout_signature_changed()
                    || has_unloaded_non_utf8_project_config(state))
            {
                state.pending_paused_config_reload = false;
                reloaded = state.reload_project_config();
            }
            if state.vfs_progress_config_version == version_before {
                // Re-scan sources and config files under the active project. If
                // `bsl-analyzer.toml` changed (valid or invalid), its `Loaded` batch
                // triggers `reload_project_config()` exactly once without duplicate errors.
                state.configure_loader();
                reloaded = state.vfs_progress_config_version != version_before;
            }
        } else if !config_reload_attempted {
            reloaded = state.reload_project_config();
        }
    }
    if pruned || reloaded {
        state.supersede_call_hierarchy_index(base_db::SourceRootId(0));
        state.reset_workspace_batch();
        for uri in state.opened_document_uris() {
            crate::handlers::notification::schedule_diagnostics(state, &uri);
        }
    }
    Ok(())
}

pub(super) fn flush_paused_load_finish(state: &mut GlobalState) -> Result<()> {
    if state.pending_paused_load_finish.is_none() || state.project_roots_paused() {
        return Ok(());
    }
    let transaction_scan_finished = state.pending_paused_load_finish.take().unwrap_or(false);
    finalize_vfs_load(state)?;
    flush_paused_vfs_events(state)?;
    if transaction_scan_finished {
        finish_metadata_rename_scan(state)?;
    }
    Ok(())
}

pub(super) fn flush_paused_metadata_rename_rescan(state: &mut GlobalState) -> Result<()> {
    if !state.pending_paused_metadata_rename_rescan || state.project_roots_paused() {
        return Ok(());
    }
    state.pending_paused_metadata_rename_rescan = false;
    if std::mem::take(&mut state.pending_paused_rescan) {
        state.prune_missing_closed_files();
    }
    if let Some(root) = state.workspace_root.clone() {
        state.set_workspace_root(root)?;
        state.metadata_rename.rescan_version = Some(state.vfs_progress_config_version);
    }
    Ok(())
}

pub(super) fn flush_paused_watch_only(state: &mut GlobalState) -> Result<()> {
    if state.pending_paused_watch_only.is_empty() {
        return Ok(());
    }
    let pending = std::mem::take(&mut state.pending_paused_watch_only);
    let (ready, mut retry): (Vec<_>, Vec<_>) = pending.into_iter().partition(|path| {
        let plain: &std::path::Path = path.as_ref();
        !stdx::read_gate::is_paused(plain)
    });
    if !ready.is_empty() {
        process_watch_only(state, ready)?;
    }
    if !retry.is_empty() {
        retry.extend(std::mem::take(&mut state.pending_paused_watch_only));
        state.pending_paused_watch_only = retry;
    }
    Ok(())
}

pub(crate) fn process_watch_only(
    state: &mut GlobalState,
    files: Vec<paths::AbsPathBuf>,
) -> Result<()> {
    const VFS_WATCH_ONLY_BATCH: usize = 64;
    // A batch the loader produced under the previous configuration can still
    // arrive after a reload; the current exclusions decide.
    let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
    let baseline_paths = state.diagnostics_baseline.observation_paths();
    let dependency_roots = state
        .project
        .as_ref()
        .map(|project| project.semantic_dependency_roots())
        .unwrap_or_default();
    let workspace_root = state.workspace_root.clone();
    let is_priority_ext_dir = |path: &std::path::Path| {
        workspace_root.as_deref().is_some_and(|root| {
            let Some(rel) = stdx::path_exclusion::strip_within(path, root) else {
                return false;
            };
            let mut comps = rel.components().filter_map(|c| match c {
                std::path::Component::Normal(s) => s.to_str(),
                _ => None,
            });
            let (first, second, third) = (comps.next(), comps.next(), comps.next());
            if third.is_some() {
                return false;
            }
            if matches!(
                (first, second),
                (Some("cfe" | "epf" | "erf" | "Расширения"), None)
                    | (Some("src"), Some("cfe" | "epf" | "erf"))
            ) {
                return true;
            }
            if !cfg!(any(windows, target_os = "macos")) {
                return false;
            }
            match (first, second) {
                (Some(a), None) => {
                    a.eq_ignore_ascii_case("cfe")
                        || a.eq_ignore_ascii_case("epf")
                        || a.eq_ignore_ascii_case("erf")
                        || stdx::case::eq_ignore_case(a, "Расширения")
                }
                (Some(a), Some(b)) => {
                    a.eq_ignore_ascii_case("src")
                        && (b.eq_ignore_ascii_case("cfe")
                            || b.eq_ignore_ascii_case("epf")
                            || b.eq_ignore_ascii_case("erf"))
                }
                _ => false,
            }
        })
    };
    let files: Vec<_> = files
        .into_iter()
        .filter(|path| {
            is_priority_ext_dir(path.as_ref())
                || !state.is_source_excluded(path.as_ref(), &mut resolved)
        })
        .filter(|path| {
            let path: &std::path::Path = path.as_ref();
            project_model::is_metadata_path(path)
                || bsl_metadata::source_layout::is_vendor_support_path(path)
                || is_priority_ext_dir(path)
                || (project_model::is_bsl_source_path(path)
                    && dependency_roots.iter().any(|root| path.starts_with(root)))
                || baseline_paths.iter().any(|baseline| baseline == path)
        })
        .collect();
    let count = files.len();
    for chunk in files.chunks(VFS_WATCH_ONLY_BATCH) {
        let mut vfs = state.vfs.write();
        for path in chunk {
            vfs.register_watch_only(vfs::VfsPath::new(path.as_path()));
        }
    }
    // Metadata XML is watch-only (content not loaded into Salsa), so its
    // edits arrive here, NOT through `process_changes`. After the initial
    // scan these are live changes — e.g. a `git pull` touching XML —
    // each of which invalidates the configuration of its owning root.
    // Refresh open documents so their diagnostics reflect the new metadata.
    if state.vfs_done {
        let changed: Vec<std::path::PathBuf> = files
            .iter()
            .filter(|path| {
                let path: &std::path::Path = path.as_ref();
                !baseline_paths.iter().any(|baseline| baseline == path)
            })
            .map(|path| AsRef::<std::path::Path>::as_ref(path).to_path_buf())
            .collect();
        let baseline_changed = changed.len() != files.len() && state.reload_diagnostics_baseline();
        if baseline_changed {
            state.reset_workspace_batch();
        }
        // Per-MDO substrate: re-discover the affected roots and re-read only
        // the changed/new XML, so resolve_metadata_object reflects the edit at
        // MDO granularity (and a disk-backed file_text never reads stale bytes).
        if baseline_changed || !changed.is_empty() {
            state.analysis_host.request_cancellation();
        }
        if !changed.is_empty() {
            state.refresh_metadata_substrate(&changed);
            // Coarse path: load_configuration is still the authoritative consumer
            // until the per-MDO resolvers are migrated, so keep bumping its root.
            state
                .analysis_host
                .raw_database_mut()
                .bump_config_for_paths(changed.iter().map(|p| p.as_path()));
            let is_external_root_direct_xml = |path: &std::path::Path| {
                state
                    .project
                    .as_ref()
                    .is_some_and(|project| project.is_external_root_competing_xml(path))
            };
            if changed.iter().any(|path| {
                bsl_metadata::source_layout::is_configuration_descriptor_path(path)
                    || bsl_metadata::source_layout::is_vendor_support_path(path)
                    || bsl_metadata::source_layout::is_edt_project_manifest_path(path)
                    || bsl_metadata::external_object::is_edt_external_descriptor_path(path)
                    || is_external_root_direct_xml(path)
                    || is_priority_ext_dir(path)
            }) {
                if state.config_reload_paused() {
                    // Any paused project root could block descriptor reads or
                    // project reload on the event loop; defer until unpaused.
                    state.pending_paused_config_reload = true;
                } else if state.root_layout_signature_changed() {
                    state.reload_project_config();
                } else {
                    state.apply_configuration_xml_settings();
                    crate::features_state::apply_vendor_support_to_db(
                        state.analysis_host.raw_database_mut(),
                        state.project.as_ref(),
                    );
                    state.rederive_diagnostics_ordinary_app_support();
                }
            }
            state.supersede_call_hierarchy_index(base_db::BSL_SOURCE_ROOT);
        }
        if baseline_changed || !changed.is_empty() {
            let uris = state.opened_document_uris();
            if baseline_changed {
                invalidate_diagnostics(state, &uris);
            }
            for uri in uris {
                crate::handlers::notification::schedule_diagnostics(state, &uri);
            }
            // The cancellation above dropped in-flight semantic-tokens requests.
            state.request_semantic_tokens_refresh();
        }
        if baseline_changed {
            state.mark_workspace_batch_dirty();
            state.request_workspace_diagnostic_refresh();
        }
    }
    tracing::debug!(count, vfs_done = state.vfs_done, "registered WatchOnly batch",);
    Ok(())
}

fn process_removed_recursive(state: &mut GlobalState, paths: Vec<paths::AbsPathBuf>) {
    // A removed directory subtree (a watch backend reported only the
    // directory, not each child). Expand it against the file set and
    // tombstone descendants; ignore during the initial scan.
    if !state.vfs_done {
        return;
    }
    let n = paths.len();
    let bsl_removed = state.remove_directories(&paths);
    // A removed subtree can also drop metadata MDOs; re-discovering the
    // owning roots tombstones them from the per-MDO listings.
    let removed: Vec<std::path::PathBuf> =
        paths.iter().map(|p| AsRef::<std::path::Path>::as_ref(p).to_path_buf()).collect();
    let meta_changed = state.refresh_metadata_substrate(&removed);
    if state.config_reload_paused() {
        state.pending_paused_config_reload = true;
    } else if state.root_layout_signature_changed() {
        state.reload_project_config();
    } else if meta_changed {
        state.apply_configuration_xml_settings();
        crate::features_state::apply_vendor_support_to_db(
            state.analysis_host.raw_database_mut(),
            state.project.as_ref(),
        );
        state.rederive_diagnostics_ordinary_app_support();
    }
    if bsl_removed || meta_changed {
        for uri in state.opened_document_uris() {
            crate::handlers::notification::schedule_diagnostics(state, &uri);
        }
        state.request_semantic_tokens_refresh();
    }
    tracing::info!(removed_paths = n, "processed removed directory subtree");
}

pub(super) fn flush_paused_view_config(state: &mut GlobalState) {
    if !state.pending_paused_view_config || state.project_roots_paused() {
        return;
    }
    state.pending_paused_view_config = false;
    state.refresh_root_layout_signature();
    state.update_diagnostics_config();
    state.update_features_config();
}

pub(super) fn paused_work_pending(state: &GlobalState) -> bool {
    state.pending_paused_workspace_open.is_some()
        || state.pending_paused_exclusions_refresh
        || !state.pending_paused_watch_only.is_empty()
        || (state.pending_paused_config_reload && !state.has_unreadable_source_root())
        || (state.pending_paused_rescan && !state.metadata_rename.committing())
        || state.pending_paused_view_config
        || state.pending_paused_load_finish.is_some()
        || state.pending_paused_metadata_rename_rescan
        || state.pending_paused_metadata_rename_completion.is_some()
        || !state.pending_vfs_events.is_empty()
        || !state.pending_paused_metadata_substrate.is_empty()
        || (state.scope_build_queued && (state.project_roots_paused() || state.scope_build_paused))
}

pub(super) fn invalidate_diagnostics(state: &mut GlobalState, uris: &[lsp_types::Url]) {
    for uri in uris {
        if let Some(token) = state.diagnostics_tokens.remove(uri) {
            token.cancel();
        }
        *state.diagnostics_generation.entry(uri.clone()).or_default() += 1;
    }
}
