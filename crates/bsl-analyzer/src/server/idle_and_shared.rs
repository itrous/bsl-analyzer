use super::loader::invalidate_diagnostics;
use crate::global_state::GlobalState;

/// How long the event loop must stay silent before an idle tick fires. Salsa evicts
/// beyond the LRU caps only at a revision boundary, so a session that loads, navigates
/// cross-module and then sits without edits retains every touched file's memos — and
/// jemalloc returns their pages only after they are actually freed. The tick is the
/// only trim trigger outside edits and workspace-batch chunk boundaries.
pub(super) const IDLE_TRIM_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// Consecutive idle ticks before the trim escalates from the interactive LRU profile
/// to the deep sweep profile. The deep trim also evicts the open files' parse trees
/// and lowered bodies — they re-derive cheaply on the next interaction, but not for
/// free, so it waits until the session looks abandoned rather than merely paused.
pub(super) const IDLE_TRIM_DEEP_TICKS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdleTrimKind {
    /// `enforce_lru` on the interactive caps: drops the cross-module navigation tail
    /// beyond each query's cap, keeps the open files' working set.
    Shallow,
    /// `enforce_lru_deep`: one eviction pass on the small sweep caps, then the
    /// interactive caps are restored — the resident set shrinks to a cold floor.
    Deep,
}

/// Kill switch: `BSL_IDLE_TRIM=0` (or `off`) disables the idle trim entirely, leaving
/// eviction to edits and workspace-batch boundaries as before.
fn idle_trim_disabled() -> bool {
    std::env::var("BSL_IDLE_TRIM").is_ok_and(|v| v == "0" || v.eq_ignore_ascii_case("off"))
}

/// Opt-in live-session memory observability (`BSL_MEM_REPORT_IDLE=1`): print the
/// salsa memory/event tables to stderr on the first tick of each idle period (the
/// state the preceding editing burst left behind) and again right after an idle
/// trim (what the trim reclaimed). Off by default — the tables are ~50 lines per
/// snapshot and only useful while measuring a session.
fn idle_mem_report_enabled() -> bool {
    matches!(std::env::var("BSL_MEM_REPORT_IDLE").as_deref(), Ok("1"))
}

/// Memory budget in megabytes under which the idle trim is skipped, overridable via
/// `BSL_IDLE_TRIM_MEM_BUDGET_MB`. The `0` default always trims: an idle server has
/// nothing in flight to cancel, eviction beyond the caps is the point, and the cost
/// is bounded re-derivation on the next interaction.
fn idle_trim_mem_budget_mb() -> usize {
    std::env::var("BSL_IDLE_TRIM_MEM_BUDGET_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
}

/// Decide whether this idle tick trims, and how hard. `None` unless the workspace has
/// loaded, no workspace-batch sweep is active (its chunks run between loop wakes and
/// hold a db snapshot the trim would block on; the sweep also has its own trim
/// schedule — a sweep parked on a disk change holds no snapshot and runs no schedule
/// until the change is applied, which may be never, so it does not count), every interactive snapshot has drained, the process is over the idle
/// budget, and the stage has not already run for this idle period. Pure so the
/// schedule is testable with an injected budget signal.
pub(super) fn idle_trim_kind(state: &GlobalState, over_budget: bool) -> Option<IdleTrimKind> {
    let batch_active = state.workspace_batch_in_flight
        || (state.workspace_batch_plan.is_some()
            && !crate::handlers::workspace_batch::workspace_batch_parked(state));
    if !state.vfs_done
        || batch_active
        || !state.interactive_analysis_quiescent()
        || !over_budget
        || state.idle_ticks == 0
    {
        return None;
    }
    if state.idle_ticks >= IDLE_TRIM_DEEP_TICKS && !state.idle_deep_trimmed {
        return Some(IdleTrimKind::Deep);
    }
    if !state.idle_shallow_trimmed {
        return Some(IdleTrimKind::Shallow);
    }
    None
}

/// Take the baseline whatever comes next will be answered from, reloading it first when
/// the ground moved under it.
///
/// The watcher is armed asynchronously, after the loader has already announced the load
/// finished; a baseline write landing before that raises no event, and the snapshot the
/// initial load produced would otherwise answer for the life of the process. Asking here
/// puts the LSP server on the resident's discipline: the reading a load produced is
/// compared with disk before anything is answered from it — and every branch of the loop
/// answers, the loader's finalize by publishing the documents opened during the load.
pub(super) fn refresh_diagnostics_baseline(state: &mut GlobalState) {
    if state.refresh_diagnostics_baseline() {
        answer_from_the_reloaded_baseline(state);
    }
}

/// The baseline in hand changed: everything answered from the old one is answered again.
pub(super) fn answer_from_the_reloaded_baseline(state: &mut GlobalState) {
    state.reset_workspace_batch();
    state.analysis_host.request_cancellation();
    // Without an editor view, shared requests run on the owner's store, which the
    // cancellation above cannot reach; a new request generation retries their answers.
    if state.analysis_host.is_shared() {
        state.shared_request_generation = state.shared_request_generation.wrapping_add(1);
    }
    let uris = state.opened_document_uris();
    invalidate_diagnostics(state, &uris);
    for uri in uris {
        crate::handlers::notification::schedule_diagnostics(state, &uri);
    }
    state.mark_workspace_batch_dirty();
    state.request_workspace_diagnostic_refresh();
}

/// Handle one idle tick: advance the idle clock and, when [`idle_trim_kind`] says so,
/// trim the Salsa LRU, release this thread's shared green-node cache, and purge the
/// allocator so the freed pages actually leave RSS instead of sitting in jemalloc's
/// retention. Runs on the event-loop thread, which owns `&mut` to the database; the
/// quiescence gate guarantees no live snapshot, so the exclusive borrow cannot block.
pub(super) fn handle_idle_tick(state: &mut GlobalState) {
    if state.workspace_disk_gate().is_frozen() {
        return;
    }
    state.idle_ticks = state.idle_ticks.saturating_add(1);

    // Ref-only git movement (fetch/rebase/reset) produces no file events; the
    // idle tick is the only place that notices it.
    state.check_scope_ref_drift();

    // Ahead of the trim kill-switch on purpose: measuring raw accumulation with
    // `BSL_IDLE_TRIM=0` still needs the idle snapshot.
    if idle_mem_report_enabled() && state.idle_ticks == 1 {
        let db = state.analysis_host.raw_database_mut();
        const LABEL: &str = "idle (first tick after activity)";
        crate::mem_report::print_salsa_memory_report(db, LABEL);
        crate::mem_report::print_salsa_event_report(db, LABEL);
    }

    idle_trim(state);

    // A job parked on a disk change the watcher never delivered is retried at this cadence:
    // nothing else would move the revision it waits on. Lifted after the trim, which a
    // parked sweep does not hold back.
    if let Some(plan) = state.workspace_batch_plan.as_mut() {
        plan.parked_at = None;
    }
    state.shared_metadata_warm_parked_at = None;
    state.foreign_bindings_priming.parked_at = None;
    state.release_parked_diagnostics(true);
}

fn idle_trim(state: &mut GlobalState) {
    if idle_trim_disabled() {
        return;
    }

    let over_budget = crate::handlers::workspace_batch::over_mem_budget(idle_trim_mem_budget_mb());
    let Some(kind) = idle_trim_kind(state, over_budget) else {
        return;
    };

    state.analysis_host.enforce_lru(kind == IdleTrimKind::Deep);
    syntax::clear_shared_node_cache();

    if kind == IdleTrimKind::Deep {
        // The green-node caches are thread-local and never evict, so the parse trees
        // this thread's clear just released stay pinned by every task-pool worker
        // that ever parsed — reach them through a pool broadcast. Detached jobs, so
        // their completion does not read as loop activity and reset the idle clock.
        // The workers clear asynchronously; pages they free after the purge below
        // are returned by jemalloc's decay instead.
        if let Err(err) = state.task_pool.try_broadcast(syntax::clear_shared_node_cache) {
            tracing::debug!(?err, "idle trim: worker green-node cache clear skipped");
        }
        // The raw-spelling side of the NormName pool is an accelerator cache
        // that grows with edit churn; dropping it never invalidates ids.
        intern::trim_raw_cache();
    }
    profile::purge_allocator();

    if idle_mem_report_enabled() {
        let db = state.analysis_host.raw_database_mut();
        let label = format!("idle post-trim ({kind:?})");
        crate::mem_report::print_salsa_memory_report(db, &label);
        crate::mem_report::print_salsa_event_report(db, &label);
    }

    state.idle_shallow_trimmed = true;
    if kind == IdleTrimKind::Deep {
        state.idle_deep_trimmed = true;
    }
    tracing::info!(?kind, idle_ticks = state.idle_ticks, "idle Salsa LRU trim");
}

pub(super) fn refresh_shared_readiness(state: &mut GlobalState) -> bool {
    let first_ready_generation = state.shared_owner_generation.is_none();
    let readiness = state.analysis_host.owner().map(|owner| owner.readiness());
    match readiness {
        Some(mcp_server::WorkspaceReadiness::Ready { generation }) => {
            state.shared_configuration_error = None;
            if state.shared_owner_generation != Some(generation) {
                state.shared_owner_generation = Some(generation);
                state.mark_shared_view_changed();
            }
            state.ensure_shared_view();
            if let Some(view) = state.analysis_host.view() {
                state.shared_seed_queued =
                    !(state.shared_view_seeded && view.generation() == generation);
            }
            state.vfs_done = state.shared_view_seeded
                && (!state.analysis_host.is_worktree()
                    || state
                        .analysis_host
                        .view()
                        .is_some_and(|view| view.generation() == generation));
        }
        Some(mcp_server::WorkspaceReadiness::Frozen { generation, error }) => {
            if state.shared_configuration_error.as_ref() != Some(&error) {
                state.show_error_message(error.clone());
                state.shared_configuration_error = Some(error);
            }
            state.shared_owner_generation = Some(generation);
            state.ensure_shared_view();
            state.shared_seed_queued = !state.shared_view_seeded
                || state.analysis_host.view().is_some_and(|view| view.generation() != generation);
            state.vfs_done = state.shared_view_seeded;
        }
        Some(mcp_server::WorkspaceReadiness::RejectedScope(message)) => {
            if !state.project_rejected {
                state.show_error_message(message);
            }
            state.project_rejected = true;
            state.vfs_done = false;
            state.shared_seed_queued = false;
        }
        Some(mcp_server::WorkspaceReadiness::Failed(message)) => {
            if state.analysis_host.is_worktree() {
                state.shutdown_requested = true;
            }
            state.show_error_message(message);
            state.vfs_done = false;
            state.shared_seed_queued = false;
        }
        _ => state.vfs_done = false,
    }
    first_ready_generation && state.vfs_done && state.shared_owner_generation.is_some()
}

/// Adopt the project the owner accepted, and bring the open documents in line with its
/// exclusions: the ones it now covers leave the view, the ones it no longer covers return.
pub(super) fn apply_shared_project(
    state: &mut GlobalState,
    root: std::path::PathBuf,
    project: project_model::Project,
) {
    let first_project = state.project.is_none();
    state.adopt_shared_project(root, project);
    crate::handlers::notification::forget_lifted_client_named(state);
    if first_project {
        crate::handlers::notification::name_documents_opened_before_the_first_project(state);
    }
    let excluded: Vec<_> = state
        .opened_document_uris()
        .into_iter()
        .filter(|uri| crate::handlers::notification::is_excluded_document(state, uri))
        .collect();
    for uri in excluded {
        if let Ok(file_id) = crate::lsp::file_id(state, &uri) {
            if let Some(view) = state.analysis_host.view_mut() {
                view.close(file_id);
            }
            state.open_files.remove(&file_id);
        }
        crate::handlers::notification::withdraw_document_diagnostics(state, &uri);
    }
    readmit_shared_documents(state);
    state.sync_detached_sources();
}

/// Put back into the view the open documents the exclusions no longer cover, with the
/// editor's buffer as their text: one taken out by an earlier exclusion and one opened while
/// it was in force alike. Only didOpen otherwise puts a document into the view.
fn readmit_shared_documents(state: &mut GlobalState) {
    for uri in state.opened_document_uris() {
        if crate::handlers::notification::is_excluded_document(state, &uri) {
            continue;
        }
        if state.open_file_uri_ids.get(&uri).is_some_and(|id| state.open_files.contains(id)) {
            continue;
        }
        let Some(text) = state.mem_docs.get(&uri) else { continue };
        match state.vfs_file_for_url(&uri) {
            Ok(file_id) => {
                crate::handlers::notification::open_shared_document(state, &uri, file_id, &text)
            }
            Err(error) => {
                tracing::warn!(%uri, %error, "cannot readmit a no longer excluded document")
            }
        }
    }
}
