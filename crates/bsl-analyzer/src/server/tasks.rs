use anyhow::Result;
use lsp_server::Notification;

use super::idle_and_shared::{
    answer_from_the_reloaded_baseline, apply_shared_project, refresh_shared_readiness,
};
use super::latency_retry::handle_latency_request_finished;
use crate::global_state::{DispatchStamp, GlobalState};

/// Whether a real panic in the store could have reached a job dispatched at `dispatched`.
fn panic_in_store_since(state: &GlobalState, dispatched: DispatchStamp) -> bool {
    crate::panic_watch::panicked_in(state.analysis_host.raw_database(), dispatched.revision)
}

pub(crate) fn handle_task(state: &mut GlobalState, task: crate::global_state::Task) -> Result<()> {
    use crate::global_state::Task;

    match task {
        Task::PlatformHelpLoaded { workspace_root, initial_exclusions } => {
            crate::help_bootstrap::open_workspace(state, workspace_root, initial_exclusions);
        }
        Task::DiskReadCompleted { epoch, task, cancelled } => {
            let read = state.try_disk_read().ok();
            let current_view = matches!(&*task, Task::SharedWorkspaceSeedReady { .. })
                || state.analysis_host.view().is_none_or(|view| {
                    state.analysis_host.accepts_worktree_generation(view.generation())
                });
            if current_view
                && read.as_ref().is_some_and(|read| read.epoch() == epoch && read.is_current())
            {
                return handle_task(state, *task);
            }
            match &*cancelled {
                Task::SharedMetadataWarmed { .. } => {
                    state.shared_metadata_warm_in_flight = false;
                    state.shared_metadata_warm_pending = true;
                    state.shared_metadata_warm_parked_at = None;
                    return Ok(());
                }
                Task::ForeignHandlerBindingsPrimed { .. } => {
                    state.foreign_bindings_priming.in_flight = false;
                    state.foreign_bindings_priming.pending = true;
                    state.foreign_bindings_priming.parked_at = None;
                    return Ok(());
                }
                Task::WorkspaceBatchChunk { .. } => {
                    state.workspace_batch_in_flight = false;
                    state.workspace_batch_token = None;
                    return Ok(());
                }
                Task::SharedWorkspaceSeedReady { .. } => {
                    // A cancelled seed releases the one-per-session slot even when its
                    // epoch was already replaced: the replacement view still owes a seed.
                    *state.shared_seed_snapshot.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    state.shared_seed_running = false;
                    state.shared_seed_queued = true;
                    return Ok(());
                }
                Task::AnalysisScopeReady { generation, .. } => {
                    state.abort_scope_build(*generation);
                    return Ok(());
                }
                Task::CallHierarchyIndexSuperseded { source_root, generation, .. }
                    if state.call_hierarchy_index.is_building(*source_root, *generation)
                        || state
                            .call_hierarchy_index
                            .is_ready_generation(*source_root, *generation) =>
                {
                    state.supersede_call_hierarchy_index(*source_root);
                }
                _ => {}
            }
            return handle_task(state, *cancelled);
        }
        Task::SharedWorkspaceChanged { generation } => {
            state.shared_generation_pending.store(false, std::sync::atomic::Ordering::Release);
            tracing::debug!(generation, "shared disk workspace generation changed");
            if let (Some(owner), Some(root)) =
                (state.analysis_host.owner().cloned(), state.workspace_root.clone())
            {
                if let mcp_server::WorkspaceRead::Ready(project) = owner.project() {
                    apply_shared_project(state, root, project);
                }
            }
            let changed = state.shared_view_seeded && state.analysis_host.catch_up();
            if changed {
                state.shared_view_seeded = true;
            }
            // A new owner generation is a disk change, possibly a checkout that moved the
            // git state the vendor-diff scope was computed against.
            state.request_scope_rebuild();
            state.maybe_spawn_scope_build();
            let first_ready_generation = refresh_shared_readiness(state);
            if changed && state.vfs_done {
                crate::handlers::notification::refresh_after_shared_catch_up(state);
            } else if first_ready_generation {
                state.request_semantic_tokens_refresh();
            }
        }
        Task::SharedWorkspaceSeedReady { epoch } => {
            state.shared_seed_running = false;
            let prepared = {
                state
                    .shared_seed_snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
            };
            if epoch == state.shared_view_epoch {
                let mut published = false;
                let owner_had_no_snapshot = prepared.is_none();
                if let Some((prepared_epoch, view)) = prepared {
                    if prepared_epoch == epoch
                        && state.analysis_host.accepts_worktree_generation(view.generation())
                    {
                        state.analysis_host.request_cancellation();
                        if let Some(current) = state.analysis_host.view_mut() {
                            if current.replace_from_prepared(view) {
                                published = true;
                                state.shared_view_seeded = true;
                                state.mark_shared_view_changed();
                                if std::env::var_os("BSL_SHARED_BACKEND_MARKERS").is_some() {
                                    tracing::info!(
                                        target: "bsl_analyzer::shared_backend",
                                        event = "lsp_editor_view_seed_published",
                                        epoch,
                                        "shared LSP editor view seed published"
                                    );
                                }
                            }
                        }
                        state.apply_view_configs_or_defer();
                    }
                }
                if state.shared_view_seeded {
                    state.analysis_host.catch_up();
                }
                let superseded_by_wake = state.shared_seed_queued;
                refresh_shared_readiness(state);
                // A frozen owner — kept on its last good configuration while a broken one
                // is in place — can have no snapshot to give while it reloads. Asking again
                // at once would start a seed thread on every turn of the loop; its next
                // publication asks instead. Preserve a wake that arrived while this empty
                // seed was in flight so a newly published frozen snapshot is not lost.
                let frozen = state.analysis_host.owner().is_some_and(|owner| {
                    matches!(owner.readiness(), mcp_server::WorkspaceReadiness::Frozen { .. })
                });
                if owner_had_no_snapshot
                    && frozen
                    && !state.shared_view_seeded
                    && !superseded_by_wake
                {
                    state.shared_seed_queued = false;
                }
                // A shared session has no loader, so its seed stands where the standalone
                // load's end stands: the priming starts before the documents are scheduled.
                // After the settings and the catch-up above, as the warm-up below is.
                if published && state.vfs_done {
                    state.prime_foreign_handler_bindings();
                }
                if state.vfs_done {
                    for uri in state.opened_document_uris() {
                        crate::handlers::schedule_diagnostics(state, &uri);
                    }
                    state.request_semantic_tokens_refresh();
                }
                // After the settings and the catch-up above: each is a write to the new
                // storage and would cancel a warm-up already running.
                if published {
                    state.warm_shared_view_metadata();
                }
            }
        }
        Task::DiagnosticsReady { uri, diagnostics, version, generation, completed_at } => {
            let current = state.diagnostics_generation.get(&uri).copied().unwrap_or(0);
            // The latest schedule has finished, so its token no longer marks work in flight.
            if generation == current {
                state.diagnostics_tokens.remove(&uri);
            }
            // Publish only the latest schedule for this uri (`== current`) and only
            // while it is still open — a result that finished after the document was
            // closed must not be published for a closed file.
            if generation == current && state.mem_docs.get_version(&uri) == Some(version) {
                let publish_delay_ms = completed_at.elapsed().as_millis() as u64;
                let diagnostic_count = diagnostics.len();
                let allocated_mb = profile::memory_usage().allocated.megabytes();
                tracing::info!(
                    %uri,
                    generation,
                    publish_delay_ms,
                    diagnostic_count,
                    allocated_mb,
                    "publishing diagnostics",
                );
                let params = lsp_types::PublishDiagnosticsParams {
                    uri,
                    diagnostics,
                    version: Some(version),
                };
                let notification =
                    Notification::new("textDocument/publishDiagnostics".to_string(), params);
                state.sender.send(notification.into())?;
            } else {
                tracing::debug!(generation, current, "discarding stale diagnostics");
            }
        }
        Task::DiagnosticsIncomplete { uri, reason, version, generation, completed_at } => {
            let is_current = state.diagnostics_generation.get(&uri) == Some(&generation)
                && state.mem_docs.get_version(&uri) == Some(version);
            if is_current {
                state.diagnostics_tokens.remove(&uri);
            }
            if is_current {
                tracing::warn!(
                    %uri,
                    ?reason,
                    elapsed_ms = completed_at.elapsed().as_millis() as u64,
                    "not publishing incomplete diagnostics; preserving the last complete result",
                );
                let params = lsp_types::LogMessageParams {
                    typ: lsp_types::MessageType::WARNING,
                    message: format!(
                        "Diagnostics for {uri} are incomplete ({reason:?}); preserving the last complete result"
                    ),
                };
                let notification = Notification::new("window/logMessage".to_string(), params);
                state.sender.send(notification.into())?;
            }
        }
        Task::DiagnosticsCancelled { uri, version, generation, kind, dispatched, completed_at } => {
            tracing::debug!(
                generation,
                ?kind,
                publish_delay_ms = completed_at.elapsed().as_millis() as u64,
                "diagnostics cancelled",
            );
            if state.diagnostics_generation.get(&uri) == Some(&generation) {
                state.diagnostics_tokens.remove(&uri);
            }
            // Batch LRU writes can cancel the latest open-buffer diagnostics too. So can a
            // write that unwinds whoever owns a query this job waits on, the fold's priming
            // among them: the waiter gets `PropagatedPanic` whatever unwound the owner, and
            // only the panic stamp tells that from a real panic, which must not be retried.
            let retried = match kind {
                salsa::Cancelled::PendingWrite | salsa::Cancelled::Local => true,
                salsa::Cancelled::PropagatedPanic => !panic_in_store_since(state, dispatched),
                _ => false,
            };
            if retried
                && state.diagnostics_generation.get(&uri) == Some(&generation)
                && state.mem_docs.get_version(&uri) == Some(version)
            {
                // A pending write from a closed file read from disk that drifted from its
                // revision, with no write since, would unwind a re-dispatch now the same
                // way, and so would a waiter's unwind behind it. It waits for the revision
                // to move or for an idle tick. An LRU eviction cuts the same way without a
                // drift and is retried at once.
                let now = DispatchStamp::of(state.analysis_host.raw_database());
                if !matches!(kind, salsa::Cancelled::Local) && now.drifted_since(dispatched) {
                    state.parked_diagnostics.insert(uri, now.revision);
                } else {
                    state.enqueue_pending_diagnostics(uri);
                }
            }
        }
        Task::SharedMetadataWarmed { cancelled, local } => {
            tracing::debug!(cancelled, "shared editor storage metadata warm-up ended");
            state.shared_metadata_warm_in_flight = false;
            // What it had parsed before the write stays memoised, so another run continues
            // from there. A cut by a disk read that drifted from its revision, with no write
            // since and other than the loop's own local cancel, unwinds another run the same
            // way until the change is applied, so it waits for the revision to move (or for
            // an idle tick) instead of restarting at once.
            if cancelled {
                state.shared_metadata_warm_pending = true;
                let now = state.dispatch_stamp();
                if !local
                    && state.shared_metadata_warm_started.is_some_and(|s| now.drifted_since(s))
                {
                    state.shared_metadata_warm_parked_at = Some(now.revision);
                }
            }
            state.start_shared_metadata_warmup();
        }
        Task::ForeignHandlerBindingsPrimed { cut } => {
            state.foreign_bindings_priming.in_flight = false;
            // What it computed before the cut stays memoised, so another run continues from
            // there, and the document whose open or edit cut it can read the fold sooner. A
            // cut by a disk read that drifted from its revision, with no write since and
            // other than the loop's own local cancel, unwinds another run the same way, so
            // it waits for the revision to move (or for an idle tick). After a real panic
            // the first form module meets it at its own boundary.
            let started = state.foreign_bindings_priming.started;
            let again = match &cut {
                Some(salsa::Cancelled::PropagatedPanic) => {
                    started.is_some_and(|started| !panic_in_store_since(state, started))
                }
                Some(salsa::Cancelled::PendingWrite | salsa::Cancelled::Local) => true,
                _ => false,
            };
            if again {
                state.foreign_bindings_priming.pending = true;
                let now = state.dispatch_stamp();
                if !matches!(cut, Some(salsa::Cancelled::Local))
                    && started.is_some_and(|started| now.drifted_since(started))
                {
                    state.foreign_bindings_priming.parked_at = Some(now.revision);
                }
            }
            state.start_foreign_handler_bindings_priming();
        }
        Task::DependenciesPreloaded { file_id, count } => {
            tracing::debug!(file_id = file_id.0, count, "dependencies preloaded");
            state.preload_tokens.remove(&file_id);
            state.preload_external_tokens.remove(&file_id);
        }
        Task::LatencyRequestFinished { key, outcome } => {
            handle_latency_request_finished(state, key, outcome)?;
        }
        Task::PreloadExternalFiles { files } => {
            use salsa::Database as _;
            if files.is_empty() {
                return Ok(());
            }
            // Cache warming only — when the pool is saturated, skip it rather
            // than park the event loop in the bounded job queue.
            if !state.task_pool.pool.has_capacity() {
                tracing::debug!("task pool saturated; external preload skipped");
                return Ok(());
            }
            let Ok(disk_read) = state.prepare_disk_read() else { return Ok(()) };
            // Queued before a reload may have excluded some of them: an excluded file is
            // not warmed, whatever id it still carries.
            let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
            let files: Vec<_> = files
                .into_iter()
                .filter(|&file_id| !state.is_file_id_excluded(file_id, &mut resolved))
                .collect();
            if files.is_empty() {
                return Ok(());
            }
            let file_count = files.len();
            let file_ids: Vec<u32> = files.iter().map(|f| f.0).collect();
            tracing::debug!(?file_ids, "preloading external files from semantic highlighting");

            let analysis = state.analysis_host.analysis();
            disk_read.register_cancel(analysis.database().cancellation_token());
            let task = analysis.warm_caches_task(&files);
            disk_read.register_cancel(task.cancellation_token());
            let first_file = files[0];

            if let Some(prev) = state.preload_external_tokens.remove(&first_file) {
                prev.cancel();
            }
            state.preload_external_tokens.insert(first_file, task.cancellation_token());

            let analysis_guard = state.note_analysis_spawned();
            let spawned = state.task_pool.pool.try_spawn(move || {
                let _disk_read = disk_read;
                let _analysis_guard = analysis_guard;
                let count = match salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
                    task.run()
                })) {
                    Ok(count) => {
                        tracing::debug!(count = file_count, "external files preloaded");
                        count
                    }
                    Err(_) => {
                        tracing::debug!(file_id = first_file.0, "external file preload cancelled");
                        0
                    }
                };
                Task::DependenciesPreloaded { file_id: first_file, count }
            });
            if spawned.is_err() {
                // Unreachable after the capacity check above; a skipped warm-up
                // costs only latency.
                tracing::debug!(
                    file_id = first_file.0,
                    "task pool rejected external preload job; skipped"
                );
                state.preload_external_tokens.remove(&first_file);
            }
        }
        Task::AnalysisProgressTick { epoch } => {
            state.handle_analysis_progress_tick(epoch);
        }
        Task::AnalysisJobFinished => {
            state.note_analysis_finished();
        }
        Task::DiagnosticsBaselineRecheck { hold } => {
            if state.recheck_diagnostics_baseline(hold) {
                answer_from_the_reloaded_baseline(state);
            }
        }
        Task::AnalysisScopeReady { generation, result, identity } => {
            state.handle_analysis_scope_ready(generation, result, identity);
        }
        Task::WorkspaceBatchChunk { generation, outcome } => {
            apply_workspace_batch_completion(state, generation, outcome)?;
        }
        Task::CallHierarchyIndexBuilt { source_root, generation, index } => {
            if !state.call_hierarchy_index.is_ready_generation(source_root, generation)
                && !state.call_hierarchy_index.publish(source_root, generation, index)
            {
                tracing::debug!(?source_root, generation, "discarding stale call hierarchy index");
            }
        }
        Task::CallHierarchyIndexFailed { source_root, generation, reason } => {
            if !state.call_hierarchy_index.fail(source_root, generation, reason) {
                tracing::debug!(
                    ?source_root,
                    generation,
                    "discarding stale call hierarchy failure"
                );
            }
        }
        Task::CallHierarchyIndexSuperseded { source_root, generation, reason } => {
            tracing::debug!(?source_root, generation, reason, "call hierarchy index superseded");
            if state.call_hierarchy_index.finish_superseded(source_root, generation) {
                state.schedule_call_hierarchy_index_build(source_root);
            }
        }
        Task::CallHierarchyIndexBuildRequested { source_root, generation } => {
            if state.call_hierarchy_index.is_prepared(source_root, generation) {
                tracing::debug!(
                    ?source_root,
                    generation,
                    "scheduling prepared call hierarchy index"
                );
                state.schedule_call_hierarchy_index_build(source_root);
            } else {
                tracing::debug!(
                    ?source_root,
                    generation,
                    "discarding stale call hierarchy prepare"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn background_task_ref(task: &crate::global_state::Task) -> &crate::global_state::Task {
    match task {
        crate::global_state::Task::DiskReadCompleted { task, .. } => background_task_ref(task),
        task => task,
    }
}

/// Chunks the batch may leave un-trimmed while over the memory budget with interactive
/// analysis in flight, before forcing a trim anyway — so resident memory stays bounded
/// even under sustained load. Boundaries under budget do not count: skipping their trim
/// is the intended steady state, not a deferral.
const WORKSPACE_BATCH_FORCE_TRIM_CHUNKS: u32 = 2;

/// How many times a chunk may unwind on `PropagatedPanic` before it is skipped. A
/// transient edit-cancellation cascade clears within a retry or two once the edit settles;
/// a genuine deterministic panic keeps unwinding and is skipped once the budget is spent,
/// rather than looping forever.
pub(super) const WORKSPACE_BATCH_MAX_PROPAGATED_RETRIES: u32 = 3;

/// Handle one chunk of the deferred whole-project batch (Stream B) completing on a
/// worker. On a computed chunk: publish its diffed diagnostics and advance the sweep. On
/// a cancellation: keep the plan and retry the same chunk. On a deterministic failure:
/// skip the chunk. See [`WorkspaceBatchOutcome`].
fn apply_workspace_batch_completion(
    state: &mut GlobalState,
    generation: u64,
    outcome: crate::global_state::WorkspaceBatchOutcome,
) -> Result<()> {
    use crate::global_state::WorkspaceBatchOutcome;

    // The chunk worker has returned, so its snapshot is dropped and the singleton
    // in-flight flag/token are free again — clear them regardless of the outcome so the
    // batch never wedges.
    state.workspace_batch_in_flight = false;
    state.workspace_batch_token = None;

    // Drop a chunk from a superseded sweep (a reset bumped the generation): the plan is
    // already gone or replaced, so there is nothing to advance and applying it could
    // republish diagnostics the new configuration no longer includes.
    if generation != state.workspace_batch_generation || state.workspace_batch_plan.is_none() {
        return Ok(());
    }

    match outcome {
        // A concurrent edit cancelled this chunk, or a file changed on disk under analysis
        // (`PendingWrite`). Keep the plan and cursor; the bottom-of-loop dispatch retries
        // the SAME chunk once the edit settles. Salsa memoization resumes it cheaply. A cut
        // by a disk read that drifted from its revision, with no write since, would unwind a
        // re-dispatch now the same way, so the chunk is parked until the revision moves (the
        // change applied) or an idle tick lifts it. Never skipped: its files are owed
        // diagnostics of the text on disk.
        WorkspaceBatchOutcome::Cancelled => {
            let now = state.dispatch_stamp();
            let plan = state.workspace_batch_plan.as_mut().expect("plan present after gate");
            if now.drifted_since(plan.dispatched) {
                plan.parked_at = Some(now.revision);
            }
            Ok(())
        }
        // Ambiguous under parallelism: a transient edit-cancellation cascade (retry) or a
        // real deterministic panic in a shared query (skip). Disambiguate by budget — retry
        // a few times, and if it keeps unwinding treat it as deterministic and skip. A claim
        // owner that unwound on a disk read that drifted from its revision, with no write
        // since, is met again by a re-dispatch at once: the chunk is parked like any drifted
        // cut, and the budget still counts.
        WorkspaceBatchOutcome::Propagated { from_claim } => {
            let now = state.dispatch_stamp();
            let over_budget = {
                let plan = state.workspace_batch_plan.as_mut().expect("plan present after gate");
                plan.chunk_retries += 1;
                if from_claim && now.drifted_since(plan.dispatched) {
                    plan.parked_at = Some(now.revision);
                }
                plan.chunk_retries > WORKSPACE_BATCH_MAX_PROPAGATED_RETRIES
            };
            if over_budget {
                tracing::warn!(
                    "workspace batch chunk exceeded propagated-panic retry budget; skipping"
                );
                skip_workspace_batch_chunk(state)
            } else {
                Ok(())
            }
        }
        // A deterministic panic: skip the chunk rather than retry it forever. Its files
        // are marked covered first, so finalize keeps their last diagnostics until the
        // next full sweep instead of reading the skip as "left scope".
        WorkspaceBatchOutcome::Failed => skip_workspace_batch_chunk(state),
        WorkspaceBatchOutcome::Computed(items) => {
            apply_workspace_batch_chunk(state, generation, items)?;
            advance_workspace_batch(state)
        }
    }
}

/// Advance the sweep past a completed (or skipped) chunk: move the cursor, trim the Salsa
/// LRU + parser caches when the process is over the sweep's memory budget (deferred
/// while interactive analysis is in flight — the trim cancels those requests — but
/// forced periodically and always on finish), and finalize when the file set is
/// exhausted. The final trim runs once on the shrunk sweep LRU profile, leaving a lean
/// post-sweep resident set.
fn advance_workspace_batch(state: &mut GlobalState) -> Result<()> {
    // `enforce_lru` cancels any in-flight interactive request exactly like an edit and
    // blocks until their snapshots drop, so only trim when no interactive analysis is in
    // flight — unless the sweep just finished (final cleanup) or too many over-budget
    // chunks have gone un-trimmed (memory valve). Computed before the mutable plan
    // borrow below.
    let quiescent = state.interactive_analysis_quiescent();
    let over_budget = {
        let plan = state.workspace_batch_plan.as_ref().expect("plan present after gate");
        crate::handlers::workspace_batch::over_mem_budget(plan.mem_budget_mb)
    };

    let (finished, do_trim) = {
        let plan = state.workspace_batch_plan.as_mut().expect("plan present after gate");
        advance_plan_cursor(plan, over_budget, quiescent)
    };

    if do_trim {
        // The worker's snapshot is dropped (its return value is the task just handled),
        // so the exclusive `&mut db` borrow is free. Salsa only trims at a revision
        // boundary, so without this a whole-corpus sweep accumulates every file's memos
        // and OOMs (the budget upstream decides *whether* memory needs releasing; this
        // block is *how*). Also release the parser's thread-local green-node cache on
        // this thread (the worker released its own before returning).
        if finished {
            // Deep final trim: the sweep's parse trees and lowered bodies are pure
            // batch working set nothing will read again, so this leaves a lean
            // post-sweep resident set instead of a full interactive window of dead
            // files. Mid-sweep trims deliberately stay on the interactive caps:
            // running the whole sweep on the shrunk profile was measured to cost
            // several percent of wall time (each trim evicts hot shared parses that
            // the next chunk re-derives) for only a marginal peak reduction.
            state.analysis_host.enforce_lru(true);
        } else {
            state.analysis_host.enforce_lru(false);
        }
        syntax::clear_shared_node_cache();
    }

    if finished {
        let (files, elapsed_ms) = {
            let plan = state.workspace_batch_plan.as_ref().expect("plan present");
            (plan.file_ids.len(), plan.started_at.elapsed().as_millis() as u64)
        };
        finalize_workspace_batch(state)?;
        state.workspace_batch_plan = None;
        tracing::info!(files, elapsed_ms, "workspace diagnostics batch complete");
    }

    Ok(())
}

/// Move the sweep cursor past one completed (or skipped) chunk and decide whether this
/// boundary trims: always on finish (final cleanup), otherwise only while over the
/// memory budget — immediately when interactive analysis is quiescent, else once the
/// deferral valve fills. Boundaries under budget skip the trim by design (the retained
/// memos accelerate later chunks) and reset the valve rather than counting toward it.
/// Pure state transition on the plan, so the scheduling matrix is testable with an
/// injected budget/quiescence signal.
pub(super) fn advance_plan_cursor(
    plan: &mut crate::global_state::WorkspaceBatchPlan,
    over_budget: bool,
    quiescent: bool,
) -> (bool, bool) {
    plan.next_chunk += 1;
    plan.chunk_retries = 0;
    if over_budget {
        plan.chunks_since_trim += 1;
    } else {
        plan.chunks_since_trim = 0;
    }
    let finished = plan.next_chunk >= plan.num_chunks;
    let do_trim = finished
        || (over_budget
            && (quiescent || plan.chunks_since_trim >= WORKSPACE_BATCH_FORCE_TRIM_CHUNKS));
    if do_trim {
        plan.chunks_since_trim = 0;
    }
    (finished, do_trim)
}

/// Mark the files of the chunk the cursor still points at as covered, then advance.
/// A skip never computed a report, but the files are still in the frozen plan, so
/// they did not leave scope: recording them stops finalize from clearing diagnostics
/// the previous sweep published. A file absent from the plan is not recorded and is
/// still cleared.
fn skip_workspace_batch_chunk(state: &mut GlobalState) -> Result<()> {
    let covered = {
        let plan = state.workspace_batch_plan.as_ref().expect("plan present after gate");
        let start = plan.next_chunk * plan.chunk_size;
        let end = (start + plan.chunk_size).min(plan.file_ids.len());
        plan.file_ids[start..end]
            .iter()
            .filter_map(|file_id| plan.file_paths.url_for_file_id(*file_id).ok())
            .collect::<Vec<_>>()
    };
    state.batch_reported.extend(covered);
    advance_workspace_batch(state)
}

/// Reconcile a fully completed sweep: a pushed file this sweep neither reported nor
/// covered by a skipped chunk is gone from scope (deleted or the scope narrowed), so
/// clear its stale diagnostics. A skipped chunk stays covered, so its last diagnostics
/// survive until a later sweep reports the file. Then reset the reported-set.
fn finalize_workspace_batch(state: &mut GlobalState) -> Result<()> {
    let stale: Vec<lsp_types::Url> = state
        .batch_pushed
        .keys()
        .filter(|uri| !state.batch_reported.contains(*uri))
        .cloned()
        .collect();
    for uri in stale {
        state.batch_pushed.remove(&uri);
        let params =
            lsp_types::PublishDiagnosticsParams { uri, diagnostics: vec![], version: None };
        let notification = Notification::new("textDocument/publishDiagnostics".to_string(), params);
        state.sender.send(notification.into())?;
    }
    state.batch_reported.clear();
    Ok(())
}

/// Apply one chunk of the deferred whole-project batch (Stream B) on the event-loop
/// thread, where `mem_docs` and `batch_pushed` are authoritative. A file opened since
/// the batch started is skipped (the interactive stream owns it); otherwise the file is
/// pushed only when its diagnostics hash changed, and cleared when it went clean.
fn apply_workspace_batch_chunk(
    state: &mut GlobalState,
    generation: u64,
    items: Vec<crate::global_state::WorkspaceBatchItem>,
) -> Result<()> {
    // Drop a chunk from a superseded sweep (a reset or a newer batch bumped the
    // generation): applying it could republish diagnostics the current configuration
    // no longer includes.
    if generation != state.workspace_batch_generation {
        return Ok(());
    }
    for item in items {
        // Record every file this sweep reported, so the completion reconcile can clear
        // entries that vanished from scope (deleted / scope narrowed) between sweeps.
        state.batch_reported.insert(item.uri.clone());
        if let Some(reason) = item.incomplete_reason {
            tracing::warn!(
                uri = %item.uri,
                ?reason,
                "workspace batch is incomplete; preserving the last complete diagnostics",
            );
            let params = lsp_types::LogMessageParams {
                typ: lsp_types::MessageType::WARNING,
                message: format!(
                    "Workspace diagnostics for {} are incomplete ({reason:?}); preserving the last complete result",
                    item.uri
                ),
            };
            let notification = Notification::new("window/logMessage".to_string(), params);
            state.sender.send(notification.into())?;
            continue;
        }

        // Handoff: a file opened mid-batch is served live by the interactive stream,
        // so the batch does not push it (that would double-report). The URI was
        // recorded above, which stops finalize from clearing a push the interactive
        // stream still owns; `handle_did_open` clears that push itself.
        let opened_file_id = crate::lsp::file_id(state, &item.uri).ok();
        if state.mem_docs.contains(&item.uri)
            || opened_file_id.is_some_and(|file_id| state.open_files.contains(&file_id))
        {
            continue;
        }

        if item.diagnostics.is_empty() {
            // Publish an empty report only to clear a file that previously had some;
            // never spam clean files that never carried batch diagnostics.
            if state.batch_pushed.remove(&item.uri).is_some() {
                let params = lsp_types::PublishDiagnosticsParams {
                    uri: item.uri,
                    diagnostics: vec![],
                    version: None,
                };
                let notification =
                    Notification::new("textDocument/publishDiagnostics".to_string(), params);
                state.sender.send(notification.into())?;
            }
            continue;
        }

        // Diff-push: republish only when the diagnostics hash moved since the last batch.
        if state
            .batch_pushed
            .get(&item.uri)
            .is_some_and(|pushed| pushed.result_id == item.result_id)
        {
            continue;
        }
        state.batch_pushed.insert(
            item.uri.clone(),
            crate::global_state::BatchPush { result_id: item.result_id, file_id: opened_file_id },
        );
        let params = lsp_types::PublishDiagnosticsParams {
            uri: item.uri,
            diagnostics: item.diagnostics,
            version: None,
        };
        let notification = Notification::new("textDocument/publishDiagnostics".to_string(), params);
        state.sender.send(notification.into())?;
    }
    Ok(())
}
