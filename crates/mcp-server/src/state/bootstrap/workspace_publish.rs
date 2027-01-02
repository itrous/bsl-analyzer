use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bsl_search::{BaselineHashMode, EmbeddingFailure, IndexProgress, SearchEngine, SearchError};

use super::token_profile::{
    is_invalid_token_profile_only, is_semantic_open_failure, semantic_runtime_status_after_publish,
    OpenedSearchEngine,
};
use super::BASELINE_CONNECT_WAIT;
#[cfg(test)]
use super::BOOT_GRAPH_RETRY_HOOK;
use crate::baseline::DeferredBaselineRuntime;
use crate::change_hub::WorkspaceChangeHub;
use crate::graph::GraphState;
use crate::state::embed::EmbedFlight;
use crate::state::types::{
    OverlayInit, OverlayWarmupState, SemanticRuntimeStatus, SharedSearchEngine, WorkspaceSearchMode,
};
use crate::state::SharedState;

impl SharedState {
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a shared handle the spawned init thread must own"
    )]
    pub(super) fn spawn_workspace_search_init(
        search_engine: SharedSearchEngine,
        initializing: Arc<AtomicBool>,
        search_boot_refusal: Arc<std::sync::OnceLock<crate::tools::search::MissingIndex>>,
        index_progress: Arc<IndexProgress>,
        semantic_runtime: Arc<Mutex<SemanticRuntimeStatus>>,
        overlay_warmup: Arc<Mutex<OverlayWarmupState>>,
        workspace_root: PathBuf,
        change_hub: WorkspaceChangeHub,
        sink_lease: crate::change_hub::CursorLease,
        baseline: DeferredBaselineRuntime,
        mode: WorkspaceSearchMode,
        graph: GraphState,
        embed_flight: Arc<EmbedFlight>,
        snapshot_source: Arc<dyn bsl_search::ModuleSnapshotSource>,
        lease: crate::workspace_lease::WorkspaceLease,
        overlay_retry: Option<Arc<crate::state::overlay_retry::OverlayRetry>>,
        root_drift_epoch: Arc<AtomicU64>,
        embedding_publish_retry_budget: std::time::Duration,
        owners: crate::state::OwnerStop,
        overlay_backlog: crate::state::overlay_backlog::OverlayBacklog,
        search_consumer: Arc<Mutex<crate::state::ConsumerPhase>>,
        embedding_prefixes: crate::state::types::EmbeddingPrefixes,
    ) {
        #[cfg(test)]
        crate::lite_probe::WORKSPACE_SEARCH_INITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let initializing_for_thread = Arc::clone(&initializing);
        let boot_refusal_for_thread = Arc::clone(&search_boot_refusal);
        let semantic_runtime_for_spawn = Arc::clone(&semantic_runtime);
        // Every way out of the init that does not start the consumer abandons it — a thread
        // that never started included: its cursor is released and nothing will feed the index.
        let abandon = crate::state::AbandonIfStill(
            Arc::clone(&search_consumer),
            crate::state::ConsumerPhase::Pending,
        );
        let spawned = std::thread::Builder::new()
            .name("bsl-search-init".to_owned())
            .spawn(move || {
                struct InitializingGuard(Arc<AtomicBool>);
                impl Drop for InitializingGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _initializing = InitializingGuard(initializing_for_thread);
                let _abandon = abandon;
                tracing::info!("search engine initialization started in background");

                // The graph is a boot subsystem like the resident, not a lazy one. In
                // SqliteLocal the fused cold build below claims and builds it; the Postgres
                // branch never reaches that claim at all, which is why a PG workspace paid for
                // a whole-config graph build mid-session, on the first `graph`/`symbol_info`
                // call. Start it here instead — ahead of the baseline connect wait, which the
                // graph does not depend on. (Other early exits are covered by the catch-all
                // start after the init returns.)
                //
                // Mode-gated on purpose: in SqliteLocal an eager kick would win the
                // `Idle → Loading` transition that `try_begin_external_build` needs, the fused
                // claim would fail, and one parse pass producing both graph and search chunks
                // would degrade into two. A warm graph cache makes either start cheap —
                // `run_load` publishes the cached build instead of rebuilding.
                // Postgres mode needs the baseline connect's outcome before it can load
                // the manifest; waiting HERE keeps the wait on this background thread
                // (never a request path) and off the slot's lock. On timeout the init
                // proceeds without a service and fails exactly like today's PG-error
                // path — offline with a visible issue, never a local reindex.
                let external_baseline = match mode {
                    WorkspaceSearchMode::PostgresRemoteOverlay => {
                        if !baseline.wait_ready(BASELINE_CONNECT_WAIT) {
                            tracing::warn!(
                                timeout_secs = BASELINE_CONNECT_WAIT.as_secs(),
                                "baseline connect still pending; workspace search init proceeds degraded"
                            );
                        }
                        baseline.external()
                    }
                    WorkspaceSearchMode::SqliteLocal => None,
                };
                let Some(_disk_read) = search_engine.disk_gate.read_until_cancelled(&|| owners.is_stopped()) else {
                    return;
                };
                let mut sink_lease = sink_lease;
                let init = Self::init_workspace_search_engine(
                    &workspace_root,
                    Some((&change_hub, crate::state::sync::WatchWaitPolicy::PRODUCTION)),
                    mode,
                    external_baseline,
                    &graph,
                    &lease,
                    &owners,
                    &embedding_prefixes,
                    embedding_publish_retry_budget,
                );

                let mut init = match init {
                    Ok(Some(init)) => init,
                    Ok(None) => {
                        if let Some(retry) = &overlay_retry {
                            retry.disarm();
                        }
                        tracing::info!(
                            superseded = lease.is_superseded(),
                            released = lease.is_released(),
                            "workspace search initialization stopped without publication"
                        );
                        return;
                    }
                    Err(error) => {
                        crate::state::missing_index::record_boot_refusal(
                            &boot_refusal_for_thread,
                            &graph,
                            &lease,
                            &error,
                        );
                        Self::set_semantic_runtime_status(
                            &semantic_runtime,
                            SemanticRuntimeStatus::from_search_error(&error),
                        );
                        // A product failure is not supersession: keep the graph independently
                        // available, but stop search retries because no engine can publish.
                        graph.ensure_loading();
                        if let Some(retry) = &overlay_retry {
                            retry.disarm();
                        }
                        tracing::warn!(%error, "workspace search engine initialization failed");
                        return;
                    }
                };

                let pending_embed = init.pending_embed.take();
                let startup_overlay = init.startup_overlay.take();
                let needs_overlay_warmup =
                    matches!(init.mode, WorkspaceSearchMode::PostgresRemoteOverlay);

                // `context_dirty` persists across restarts, so a prior run may have left marks
                // nothing of this run placed. Capture whether any survive AND the mark
                // high-water at THIS instant — both read off the engine BEFORE it moves into the
                // shared handle, and before the search consumer can stamp a mark of its own.
                // They predate every fact this run's hub delivers, so they are handed to the
                // graph as fact `0` once the engine is published and the hook can reach it.
                let has_leftover_marks =
                    init.engine.context_dirty_paths("code").map(|m| !m.is_empty()).unwrap_or(false);
                let leftover_bound = init.engine.mark_seq_handle().load(Ordering::SeqCst);

                // Wire the resident snapshot source so the overlay reindex can read text+parse
                // from the shared resident host. Set before publish so the first query already
                // sees it; the resident read itself happens in a point refresh's phase B, off the
                // engine lock, so the two locks never nest.
                init.engine.set_module_snapshot_source(snapshot_source);

                // Bring the workspace overlay online BEFORE publishing. The overlay is inert until
                // initialized (a point refresh captures nothing before that), so the
                // resident-fed incremental reindex — and overlay edit-freshness generally — is
                // unreachable in local SQLite mode without this. Done here, on the still-owned
                // engine, so it holds NO engine lock: `Prime`'s disk scan must not serialize behind
                // the shared lock (I3), and the cold FTS branch already indexes disk before
                // publishing, so a warm prime delays publish no differently.
                let overlay_result = match init.overlay_init {
                    OverlayInit::Clean(unread) => Self::startup_apply_once(&lease, &owners, || {
                        init.engine.initialize_workspace_overlay_clean_with_unread(unread.clone())
                    }),
                    OverlayInit::Prime => match init
                        .engine
                        .prime_workspace_overlay_fenced(|apply| Self::startup_apply(&lease, &owners, apply))
                    {
                        Ok(bsl_search::FenceOutcome::Applied(())) => Ok(Some(())),
                        Ok(bsl_search::FenceOutcome::TransientRefusal) => {
                            unreachable!("startup_apply retries transient refusals")
                        }
                        Ok(
                            bsl_search::FenceOutcome::Superseded
                            | bsl_search::FenceOutcome::Released,
                        ) => Ok(None),
                        // The overlay was installed; losing some vectors must not withhold the
                        // engine and with it the lexical search. Nothing is latched, since no
                        // local owner could clear it: the refused keys stay dirty and are rebuilt
                        // lexically, and their vectors wait for the next boot's prime, as before.
                        Err(error) => match error.embedding_failure() {
                            Some(_) => {
                                tracing::warn!(
                                    "workspace overlay prime left entries without vectors: {error}"
                                );
                                Ok(Some(()))
                            }
                            None => Err(error),
                        },
                    },
                    OverlayInit::RemoteWarmup => Ok(Some(())),
                };
                match overlay_result {
                    Ok(Some(())) => {}
                    Ok(None) => {
                        if let Some(retry) = &overlay_retry {
                            retry.disarm();
                        }
                        return;
                    }
                    Err(error) => {
                        crate::state::missing_index::record_boot_refusal(
                            &boot_refusal_for_thread,
                            &graph,
                            &lease,
                            &error,
                        );
                        Self::set_semantic_runtime_status(
                            &semantic_runtime,
                            SemanticRuntimeStatus::from_search_error(&error),
                        );
                        graph.ensure_loading();
                        if let Some(retry) = &overlay_retry {
                            retry.disarm();
                        }
                        return;
                    }
                }

                // The runtime verdict is derived AFTER the startup overlay outcome is known: a
                // clean overlay is `Ready`, an unfinished one is `OverlaySyncing`, and a
                // configuration refusal keeps its typed failure. When the fused build deferred
                // embeddings, `Indexing` wins — the published engine still has an empty vector
                // index, and without that ordering a concurrent semantic query could reach
                // `engine.search` on it and return a silent zero instead of degrading.
                let status_after_publish = semantic_runtime_status_after_publish(
                    &init.engine,
                    &init.mode,
                    pending_embed.is_some(),
                    &embedding_prefixes,
                    init.semantic_failure,
                    startup_overlay.as_ref(),
                );

                // Host publication follows the long-lived order used by incremental mutations:
                // engine mutex first, then the lease lifecycle mutex and file lock inside the
                // callback. Status AND the startup overlay outcome become visible in the same
                // admitted group as the engine.
                let mut engine_to_publish = Some(init.engine);
                let mut status_to_set = Some(status_after_publish);
                let mut overlay_to_set = startup_overlay;
                let published = Self::publish_engine_with_retry(
                    &search_engine,
                    &owners,
                    |slot| {
                        Self::search_fence_outcome(lease.publish_short(&mut (), |_| {
                            *slot = engine_to_publish.take();
                            if let Some(status) = status_to_set.take() {
                                Self::set_semantic_runtime_status(&semantic_runtime, status);
                            }
                            if let Some(outcome) = overlay_to_set.take() {
                                Self::set_overlay_warmup_state(&overlay_warmup, outcome);
                            }
                            Ok(())
                        }))
                    },
                    std::time::Instant::now,
                    |delay| owners.sleep(delay),
                );
                match published {
                    Ok(Some(())) => {}
                    Ok(None) => {
                        // Superseded, handed over, or told to go. Leaving is not failing: the
                        // stop gets the terminal status the embed pass already writes for it,
                        // and a takeover writes nothing over the owner that won.
                        if owners.is_stopped() {
                            Self::set_semantic_runtime_status(
                                &semantic_runtime,
                                SemanticRuntimeStatus::Stopped,
                            );
                        }
                        if let Some(retry) = &overlay_retry {
                            retry.disarm();
                        }
                        return;
                    }
                    Err(error) => {
                        crate::state::missing_index::record_boot_refusal(
                            &boot_refusal_for_thread,
                            &graph,
                            &lease,
                            &error,
                        );
                        Self::set_semantic_runtime_status(
                            &semantic_runtime,
                            SemanticRuntimeStatus::from_search_error(&error),
                        );
                        return;
                    }
                }

                graph.ensure_loading();

                // Only now: the consumer drains into the published engine, and one started
                // before this point would drop every batch it read into an engine that was
                // not there yet. Whatever became of the watch — armed, polling, or still
                // arming — the cursor has been collecting since the boot subscribed it.
                if !overlay_backlog.start(
                    Arc::clone(&search_engine),
                    lease.clone(),
                    overlay_retry.clone(),
                    owners.clone(),
                ) {
                    // The marks still get placed; what is missing is the owner that reads
                    // them back. That state is reported — the backlog says `Stopped` and
                    // every search answer carries the degraded reason — but it is worth
                    // saying once in the log too, because nothing will start this owner
                    // again for the life of the daemon.
                    tracing::warn!(
                        "the overlay backlog owner could not start; changed files stay unread                          and search answers degrade until the daemon restarts"
                    );
                }
                if let Some(cursor) = sink_lease.cursor() {
                    if Self::spawn_search_sink(
                        change_hub.clone(),
                        cursor,
                        Arc::clone(&search_engine),
                        graph.clone(),
                        overlay_retry.clone(),
                        Arc::clone(&root_drift_epoch),
                        lease.clone(),
                        owners.clone(),
                        overlay_backlog.clone(),
                        Arc::clone(&search_consumer),
                    ) {
                        sink_lease.handed_over();
                    }
                }

                if has_leftover_marks {
                    graph.consume_leftover_marks(leftover_bound);
                }

                // A boot that found the cached graph built under a different extension topology
                // asked for a whole-collection re-render before this engine existed to run it.
                // The publish that followed could not hand the request anywhere, so it is
                // honoured here — otherwise files the build skipped as byte-identical keep the
                // contexts they were given under the old topology.
                graph.flush_hook_obligations();

                tracing::info!("search engine initialization complete");

                if let Some(pending) = pending_embed {
                    // The boot pass shares the ONE embed single-flight with the post-refresh
                    // kick, so a kick that lands while boot runs is absorbed (its NULL chunks
                    // picked up by boot's rerun loop) instead of racing a second index swap.
                    Self::spawn_embed_pass(
                        Arc::clone(&search_engine),
                        owners.clone(),
                        Arc::clone(&semantic_runtime),
                        Arc::clone(&index_progress),
                        Arc::clone(&embed_flight),
                        lease.clone(),
                        pending.db_path,
                        pending.config,
                        embedding_publish_retry_budget,
                    );
                }

                // The startup warmup goes through the SAME single-flight the retries do:
                // a direct spawn here would race a driver-triggered publication and let
                // last-writer-wins install the older plan. The driver owns the semantic
                // status transitions around each pass; the `!initialized` signal makes the
                // first pass unconditional.
                if needs_overlay_warmup {
                    if let Some(retry) = &overlay_retry {
                        // The fresh kick, not the bare one: the worker's first tick may have
                        // raced this publication, collected a transient "engine unavailable"
                        // and armed its backoff — the engine appearing is exactly the kind of
                        // new fact that resets it.
                        retry.kick_fresh();
                    }
                }
            });
        if let Err(error) = spawned {
            let message = format!("failed to spawn search init thread: {error}");
            Self::set_semantic_runtime_status(
                &semantic_runtime_for_spawn,
                SemanticRuntimeStatus::Failed(message.clone()),
            );
            let _ = search_boot_refusal.set(crate::tools::search::MissingIndex::failed(message));
            initializing.store(false, Ordering::Release);
        }
    }

    pub(super) fn boot_graph_generation(
        graph: &GraphState,
        graph_project: &crate::graph::ProjectSnapshot,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        retry_budget: std::time::Duration,
    ) -> Result<Option<u64>, bsl_search::SearchError> {
        let deadline = std::time::Instant::now()
            .checked_add(retry_budget)
            .unwrap_or_else(std::time::Instant::now);
        if stop.is_stopped()
            || lease.is_released()
            || lease.is_superseded()
            || !lease.owns_caches_now()
        {
            return Ok(None);
        }
        if !graph.validate_workspace_scope() {
            return Err(bsl_search::SearchError::Index(
                "workspace cache scope changed before search preparation".to_owned(),
            ));
        }
        let retry_eligible = matches!(graph.status(), crate::graph::GraphStatus::Loading)
            && graph.graph_db_path().is_some_and(|path| path.is_file())
            && graph.inspect_unpublished(|_| ()).is_ok();
        loop {
            if stop.is_stopped()
                || lease.is_released()
                || lease.is_superseded()
                || !lease.owns_caches_now()
            {
                return Ok(None);
            }
            if !graph.validate_workspace_scope() {
                return Err(bsl_search::SearchError::Index(
                    "workspace cache scope changed before search preparation".to_owned(),
                ));
            }
            let current = graph.store().read_if_available(None, |snapshot| {
                crate::graph::scan::graph_matches_live_project_strict(
                    &snapshot.graph,
                    graph_project,
                    graph.platform_help_fingerprint(),
                )
                .then(|| snapshot.generation())
            });
            match current {
                Ok(generation) => return Ok(generation),
                Err(error)
                    if error.is_transient()
                        && retry_eligible
                        && matches!(graph.status(), crate::graph::GraphStatus::Loading)
                        && std::time::Instant::now() < deadline =>
                {
                    #[cfg(test)]
                    BOOT_GRAPH_RETRY_HOOK.with(|hook| {
                        if let Some(hook) = hook.borrow_mut().take() {
                            hook();
                        }
                    });
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    let delay = remaining.min(std::time::Duration::from_millis(100));
                    if stop.sleep(delay) {
                        return Ok(None);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        "graph database unavailable; embeddings without graph context: {error}"
                    );
                    return Ok(None);
                }
            }
        }
    }

    pub(in crate::state) fn startup_apply<T>(
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        mut apply: impl FnMut() -> Result<T, bsl_search::SearchError>,
    ) -> bsl_search::FenceOutcome<Result<T, bsl_search::SearchError>> {
        crate::state::retry_window::startup_retry(
            || {
                crate::state::missing_index::reject_foreign_workspace(
                    lease,
                    Self::search_fence_outcome(lease.publish_short(&mut (), |_| apply())),
                )
            },
            std::time::Instant::now,
            // The boot is an owner like any other: its pauses end when the daemon stops, and
            // it leaves instead of trying again.
            |delay| stop.sleep(delay),
        )
    }

    pub(in crate::state) fn startup_apply_checkpointed(
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        mut apply: impl FnMut(
            &mut dyn FnMut() -> std::ops::ControlFlow<()>,
        ) -> std::ops::ControlFlow<(), Result<(), bsl_search::SearchError>>,
    ) -> bsl_search::FenceOutcome<Result<(), bsl_search::SearchError>> {
        crate::state::retry_window::startup_retry(
            || {
                crate::state::missing_index::reject_foreign_workspace(
                    lease,
                    Self::search_fence_outcome(
                        lease.publish_checkpointed(|checkpoint| apply(checkpoint)),
                    ),
                )
            },
            std::time::Instant::now,
            |delay| stop.sleep(delay),
        )
    }

    /// Phase A of the PostgreSQL overlay, run while the engine is still unpublished: plan the
    /// local diff with no network, then publish the lexical cache, hidden paths and fingerprint
    /// rows. The semantic half is the retry driver's and is recorded as still owed.
    pub(super) fn startup_lexical_overlay(
        engine: &SearchEngine,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
    ) -> Result<Option<OverlayWarmupState>, SearchError> {
        let Some(roots) = engine.workspace_roots().cloned() else {
            return Ok(Some(OverlayWarmupState::LexicalOnly));
        };
        let embedder_config = engine.embedder_config();
        let embedder_available = embedder_config.is_some();
        let dirty_before = engine.workspace_overlay_publication_baseline()?;
        let warm_cache = engine.workspace_overlay_embedding_cache_snapshot()?;
        let planned = SearchEngine::plan_workspace_overlay_standalone(
            engine.db_path(),
            embedder_config,
            &roots,
            true,
            BaselineHashMode::NormalizedChunks,
            warm_cache,
            engine.graph_context_provider(),
            &dirty_before.retry_distrusted(),
        )?;
        let (plan, cached_vectors, semantic_failure) = planned.into_parts();
        let embedded_paid = cached_vectors.len();
        let plan_empty = plan.is_empty();
        let scan_unreadable = plan.scan_unreadable();
        let scan_canonical_fallbacks = plan.scan_canonical_fallbacks();
        let mut staged = engine.stage_workspace_overlay_lexical_publication(
            plan,
            cached_vectors,
            &dirty_before,
        )?;
        let published = Self::startup_apply_checkpointed_value(lease, stop, |checkpoint| {
            engine.apply_staged_workspace_overlay_lexical_publication(&mut staged, checkpoint)
        })?;
        let Some(published) = published else {
            return Ok(None);
        };
        let (overlay_files, unread_keys, gate_deferred, persist_ok) = match published {
            bsl_search::PublishOutcome::Applied {
                gate_deferred,
                persist_ok,
                overlay_files,
                unread_keys,
                ..
            } => (overlay_files, unread_keys, gate_deferred, persist_ok),
            bsl_search::PublishOutcome::Superseded => {
                return Ok(Some(OverlayWarmupState::Superseded));
            }
        };
        let unembedded = engine.workspace_overlay_retry_signals()?.unembedded_entries;
        Ok(Some(Self::lexical_warmup_outcome(
            plan_empty,
            overlay_files,
            embedded_paid,
            scan_unreadable,
            scan_canonical_fallbacks,
            unread_keys + gate_deferred,
            !persist_ok,
            semantic_failure,
            embedder_available,
            unembedded,
        )))
    }

    /// Publish the engine into the shared slot, retrying the lease the way every startup
    /// publication does — and holding the engine for the ATTEMPT only.
    ///
    /// The order the long-lived mutations use, engine mutex first and then the lease, is a
    /// property of one attempt. The pause between attempts is not: a transient refusal means
    /// another process holds the lease lock, and sleeping that out under the engine mutex
    /// stops every graph publication, every mark consumption and every request that needs the
    /// engine — for as long as the FOREIGN holder lasts. A request path cannot wait that out:
    /// it is capped at thirty seconds and answers `TimedOut`.
    pub(super) fn publish_engine_with_retry(
        shared: &crate::state::SharedSearchEngine,
        owners: &crate::state::OwnerStop,
        mut publish: impl FnMut(
            &mut Option<bsl_search::SearchEngine>,
        )
            -> bsl_search::FenceOutcome<Result<(), bsl_search::SearchError>>,
        now: impl FnMut() -> std::time::Instant,
        sleep: impl FnMut(std::time::Duration) -> bool,
    ) -> Result<Option<()>, bsl_search::SearchError> {
        let outcome = crate::state::retry_window::startup_retry(
            || match shared.acquire_for_owner(owners) {
                Ok(mut guard) => publish(&mut guard),
                // Leaving is not failing. `Released` is what every caller already reads as
                // "nothing was written", and it is what a handover answers too.
                Err(crate::tools::search::OwnerLockRefused::Closing) => {
                    bsl_search::FenceOutcome::Released
                }
                Err(error) => {
                    bsl_search::FenceOutcome::Applied(Err(bsl_search::SearchError::Index(format!(
                        "workspace search engine lock poisoned: {error}"
                    ))))
                }
            },
            now,
            sleep,
        );
        match outcome {
            bsl_search::FenceOutcome::Applied(Ok(())) => Ok(Some(())),
            bsl_search::FenceOutcome::Applied(Err(error)) => Err(error),
            bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released => Ok(None),
            bsl_search::FenceOutcome::TransientRefusal => {
                unreachable!("startup_retry retries transient refusals")
            }
        }
    }

    pub(super) fn startup_apply_once<T>(
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        operation: impl FnOnce() -> Result<T, bsl_search::SearchError>,
    ) -> Result<Option<T>, bsl_search::SearchError> {
        let mut operation = Some(operation);
        let mut value = None;
        let outcome = Self::startup_apply(lease, stop, || {
            value = Some(operation.take().expect("startup apply runs once")()?);
            Ok(())
        });
        match outcome {
            bsl_search::FenceOutcome::Applied(Ok(())) => Ok(value),
            bsl_search::FenceOutcome::Applied(Err(error)) => Err(error),
            bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released => Ok(None),
            bsl_search::FenceOutcome::TransientRefusal => {
                unreachable!("startup_apply retries transient refusals")
            }
        }
    }

    pub(super) fn startup_apply_checkpointed_value<T>(
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        mut operation: impl FnMut(
            &mut dyn FnMut() -> std::ops::ControlFlow<()>,
        )
            -> std::ops::ControlFlow<(), Result<T, bsl_search::SearchError>>,
    ) -> Result<Option<T>, bsl_search::SearchError> {
        let mut value = None;
        let outcome = Self::startup_apply_checkpointed(lease, stop, |checkpoint| {
            match operation(checkpoint) {
                std::ops::ControlFlow::Break(()) => std::ops::ControlFlow::Break(()),
                std::ops::ControlFlow::Continue(Err(error)) => {
                    std::ops::ControlFlow::Continue(Err(error))
                }
                std::ops::ControlFlow::Continue(Ok(result)) => {
                    value = Some(result);
                    std::ops::ControlFlow::Continue(Ok(()))
                }
            }
        });
        match outcome {
            bsl_search::FenceOutcome::Applied(Ok(())) => Ok(value),
            bsl_search::FenceOutcome::Applied(Err(error)) => Err(error),
            bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released => Ok(None),
            bsl_search::FenceOutcome::TransientRefusal => {
                unreachable!("startup apply retries transient refusals")
            }
        }
    }

    pub(super) fn open_search_engine_fenced(
        db_path: &Path,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        embedding_prefixes: &crate::state::types::EmbeddingPrefixes,
    ) -> Result<Option<OpenedSearchEngine>, bsl_search::SearchError> {
        #[cfg(test)]
        crate::lite_probe::CODE_INDEX_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let token_profile_requested = embedding_prefixes.token_profile.is_some();
        let mut semantic_failure = None;
        let embedding = match Self::embedding_config_with_prefixes(Some(embedding_prefixes)) {
            Ok(config) => config,
            Err(error) if is_invalid_token_profile_only(&error, embedding_prefixes) => {
                semantic_failure = error.embedding_failure();
                None
            }
            Err(error) => return Err(error),
        };
        let opened = match embedding {
            Some(config) => match SearchEngine::new_fenced(db_path, config, |apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }) {
                Ok(opened) => Ok(opened),
                Err(error) if is_semantic_open_failure(&error, embedding_prefixes) => {
                    semantic_failure = Some(error.embedding_failure().unwrap_or_else(|| {
                        EmbeddingFailure::new(
                            bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                        )
                    }));
                    SearchEngine::fts_only_fenced(db_path, |apply| {
                        Self::startup_apply_checkpointed(lease, stop, apply)
                    })
                }
                Err(error) => return Err(error),
            },
            None => SearchEngine::fts_only_fenced(db_path, |apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }),
        }?;
        Ok(match opened {
            bsl_search::FenceOutcome::Applied(engine) => {
                if token_profile_requested && semantic_failure.is_none() && !engine.has_semantic() {
                    semantic_failure = Some(EmbeddingFailure::new(
                        bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                    ));
                }
                Some(OpenedSearchEngine { engine, semantic_failure })
            }
            bsl_search::FenceOutcome::TransientRefusal => {
                unreachable!("startup_apply retries transient refusals")
            }
            bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released => None,
        })
    }

    pub(super) fn open_workspace_overlay_search_engine_fenced(
        db_path: &Path,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        embedding_prefixes: &crate::state::types::EmbeddingPrefixes,
    ) -> Result<Option<OpenedSearchEngine>, bsl_search::SearchError> {
        #[cfg(test)]
        crate::lite_probe::CODE_INDEX_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let token_profile_requested = embedding_prefixes.token_profile.is_some();
        let mut semantic_failure = None;
        let embedding = match Self::embedding_config_with_prefixes(Some(embedding_prefixes)) {
            Ok(config) => config,
            Err(error) if is_invalid_token_profile_only(&error, embedding_prefixes) => {
                semantic_failure = error.embedding_failure();
                None
            }
            Err(error) => return Err(error),
        };
        let opened = match embedding {
            Some(config) => {
                match SearchEngine::semantic_overlay_only_fenced(db_path, config, |apply| {
                    Self::startup_apply_checkpointed(lease, stop, apply)
                }) {
                    Ok(opened) => Ok(opened),
                    Err(error) if is_semantic_open_failure(&error, embedding_prefixes) => {
                        semantic_failure = Some(error.embedding_failure().unwrap_or_else(|| {
                            EmbeddingFailure::new(
                                bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                            )
                        }));
                        SearchEngine::fts_only_fenced(db_path, |apply| {
                            Self::startup_apply_checkpointed(lease, stop, apply)
                        })
                    }
                    Err(error) => return Err(error),
                }
            }
            None => SearchEngine::fts_only_fenced(db_path, |apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }),
        }?;
        Ok(match opened {
            bsl_search::FenceOutcome::Applied(engine) => {
                if token_profile_requested && semantic_failure.is_none() && !engine.has_semantic() {
                    semantic_failure = Some(EmbeddingFailure::new(
                        bsl_search::EmbeddingFailureCode::EmbeddingInvalidConfig,
                    ));
                }
                Some(OpenedSearchEngine { engine, semantic_failure })
            }
            bsl_search::FenceOutcome::TransientRefusal => {
                unreachable!("startup_apply retries transient refusals")
            }
            bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released => None,
        })
    }

    /// Configure the engine and declare whether it serves an external baseline.
    ///
    /// Written as one named step because the two halves belong to different worlds: the
    /// configuration mutates PROCESS state (`initialize_workspace_roots` refuses a second
    /// table outright), while the declaration is a store transaction the startup retry may
    /// roll back and run again. Keeping the configuration inside that retried closure is what
    /// turns ordinary lock contention into `workspace roots are already initialized`.
    pub(super) fn configure_and_declare_baseline(
        engine: &mut SearchEngine,
        roots: bsl_search::WorkspaceRoots,
        hash_mode: BaselineHashMode,
        serves_external_baseline: bool,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
    ) -> Result<Option<()>, bsl_search::SearchError> {
        Self::configure_workspace_engine(engine, roots, hash_mode)?;
        Self::startup_apply_checkpointed_value(lease, stop, |checkpoint| {
            engine.set_serves_external_baseline_checkpointed(serves_external_baseline, checkpoint)
        })
    }

    fn configure_workspace_engine(
        engine: &mut SearchEngine,
        workspace_roots: bsl_search::WorkspaceRoots,
        hash_mode: BaselineHashMode,
    ) -> Result<(), bsl_search::SearchError> {
        engine.initialize_workspace_roots(workspace_roots)?;
        if let Some(roots) = engine.workspace_roots() {
            crate::project::record_served_roots(roots);
        }
        engine.set_workspace_baseline_hash_mode(hash_mode);
        Ok(())
    }

    pub(super) fn roots_of(
        project: &project_model::Project,
        excluded: &[PathBuf],
    ) -> bsl_search::WorkspaceRoots {
        crate::project::workspace_roots(project, excluded).0
    }

    pub(super) fn semantic_runtime_status_for_mode(
        engine: &SearchEngine,
        mode: &WorkspaceSearchMode,
    ) -> SemanticRuntimeStatus {
        match mode {
            WorkspaceSearchMode::SqliteLocal | WorkspaceSearchMode::PostgresRemoteOverlay => {
                if engine.has_semantic() {
                    SemanticRuntimeStatus::Ready
                } else {
                    SemanticRuntimeStatus::Disabled
                }
            }
        }
    }

    /// Whether the persisted manifest was fetched for exactly this snapshot. The
    /// snapshot id is the strong per-publish key; the fingerprint must ALSO agree
    /// (including a both-`None` pair from publishers that never stamp one) so a
    /// re-published snapshot that reused an id can never serve stale fingerprints.
    pub(super) fn baseline_manifest_matches_snapshot(
        record: &bsl_search::BaselineManifestRecord,
        snapshot: &bsl_search::Snapshot,
    ) -> bool {
        record.snapshot_id == snapshot.id.0 && record.fingerprint == snapshot.fingerprint
    }

    /// A failed Postgres-mode init must not leave a manifest behind that a later boot
    /// could mistake for a valid warm cache. The clear itself failing only costs that
    /// boot a manifest re-download, so it is not worth failing over.
    pub(super) fn clear_baseline_manifest_best_effort(
        store: &bsl_search::Store,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
    ) {
        let cleared = Self::startup_apply_checkpointed_value(lease, stop, |checkpoint| match store
            .clear_baseline_manifest_checkpointed(checkpoint)
        {
            Ok(std::ops::ControlFlow::Continue(())) => std::ops::ControlFlow::Continue(Ok(())),
            Ok(std::ops::ControlFlow::Break(())) => std::ops::ControlFlow::Break(()),
            Err(error) => std::ops::ControlFlow::Continue(Err(error)),
        });
        if let Err(error) = cleared {
            tracing::warn!("failed to clear stale workspace baseline manifest: {error}");
        }
    }
}
