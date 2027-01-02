use std::path::PathBuf;
use std::sync::Arc;

#[cfg(test)]
use bsl_search::SearchEngine;
use bsl_search::{BaselineHashMode, CorpusId};

use crate::baseline::ExternalBaselineService;
use crate::change_hub::WorkspaceChangeHub;
use crate::graph::GraphState;
#[cfg(test)]
use crate::state::types::OverlayWarmupState;
use crate::state::types::{OverlayInit, PendingEmbed, WorkspaceSearchInit, WorkspaceSearchMode};
use crate::state::SharedState;

impl SharedState {
    /// `watch` is the change hub this boot's baseline must not outrun, with how long to
    /// wait for it. Every read below is a baseline, and a baseline taken before the watch
    /// armed can be older than the oldest change anyone will ever report — a window that
    /// used to be paid for afterwards by a full rescan of every root. Waiting instead of
    /// paying costs the arming time once; the rescan cost a walk plus a stat and a full
    /// read of every file in the configuration, on every boot. `None` (tests, and the
    /// entry points that have no hub) waits for nothing and reports no watch.
    #[allow(
        clippy::too_many_arguments,
        reason = "the input profile stays explicit beside the workspace ownership controls"
    )]
    pub(in crate::state) fn init_workspace_search_engine(
        workspace_root: &std::path::Path,
        watch: Option<(&WorkspaceChangeHub, crate::state::sync::WatchWaitPolicy)>,
        mode: WorkspaceSearchMode,
        external_baseline: Option<Arc<ExternalBaselineService>>,
        graph: &GraphState,
        lease: &crate::workspace_lease::WorkspaceLease,
        stop: &crate::state::OwnerStop,
        embedding_prefixes: &crate::state::types::EmbeddingPrefixes,
        graph_retry_budget: std::time::Duration,
    ) -> Result<Option<WorkspaceSearchInit>, bsl_search::SearchError> {
        #[cfg(test)]
        crate::lite_probe::CODE_INDEX_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The graph carries the resolved cache layout, so this pass reads the tree
        // through the same holes the watch does — the cache and the service directories
        // of the workspace root — instead of re-deriving where the cache is.
        let excluded: Vec<PathBuf> =
            graph.cache().map(|cache| cache.exclusions(workspace_root)).unwrap_or_default();
        // Every read below is a baseline, so it waits for the watch first: from then on the
        // stream covers everything after it. A hub that cannot watch polls instead, and its
        // consumers reconcile once — either way the consumer below runs.
        if let Some((hub, policy)) = watch {
            Self::await_watch(hub, stop, policy);
        }
        // The wait above ends on a stop as readily as on an armed watch, and what follows is
        // the whole boot: opening the store, walking the tree, indexing it. A daemon that has
        // been told to go does none of that — the caller reads `None` as "nothing was
        // published", which is exactly what happened.
        if stop.is_stopped() {
            return Ok(None);
        }
        // The daemon only reaches this after `workspace()` validated the project;
        // a config broken by a mid-session edit keeps search down, loudly.
        let project = match crate::project::at(workspace_root) {
            Ok(project) => project,
            Err(e) => {
                tracing::error!(error = %e, "invalid project; workspace search stays offline");
                return Err(bsl_search::SearchError::Index(format!("invalid project: {e}")));
            }
        };
        if !graph.validate_workspace_scope() {
            return Err(bsl_search::SearchError::Index(
                "workspace cache scope changed before search preparation".to_owned(),
            ));
        }
        if lease.coordination_failed() {
            tracing::warn!("workspace cache lease unavailable; workspace search stays offline");
            return Err(bsl_search::SearchError::Index(
                crate::state::missing_index::WORKSPACE_CACHE_UNAVAILABLE.to_owned(),
            ));
        }
        if lease.foreign_workspace().is_some() {
            tracing::warn!(
                "workspace cache belongs to another workspace; workspace search stays offline"
            );
            return Err(bsl_search::SearchError::Index(
                crate::state::missing_index::WORKSPACE_CACHE_FOREIGN.to_owned(),
            ));
        }
        let cache = if let Some(cache) = graph.cache().cloned() {
            cache
        } else {
            crate::cache::WorkspaceCacheLayout::for_project_in_current_dir(
                &project,
                None,
                crate::cache::expected_scope_from_env()
                    .map_err(|error| bsl_search::SearchError::Index(error.to_string()))?
                    .as_deref(),
            )
            .map_err(|error| bsl_search::SearchError::Index(error.to_string()))?
        };
        cache
            .verify_project(&project)
            .map_err(|error| bsl_search::SearchError::Index(error.to_string()))?;
        if !graph.validate_workspace_scope() {
            return Err(bsl_search::SearchError::Index(
                "workspace cache scope changed before search store preparation".to_owned(),
            ));
        }
        cache.ensure().map_err(|error| bsl_search::SearchError::Index(error.to_string()))?;
        let db_path = cache.search_db_path();
        let source_path = project.source_path().to_path_buf();

        // Branch by the configured MODE, never by baseline presence: in Postgres mode a
        // missing service (connect failed / still pending past the wait) must leave the
        // search offline with a visible issue. Falling through to the local branch here
        // would silently start a full local reindex of the whole configuration — the
        // exact cost Postgres mode exists to avoid.
        if matches!(mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
            let Some(external_baseline) = external_baseline
                .as_ref()
                .filter(|baseline| matches!(baseline.corpus(), CorpusId::WorkspaceCode))
            else {
                tracing::warn!(
                    "Postgres workspace mode is configured but the shared baseline is \
                     unavailable; workspace search stays offline (no local fallback)"
                );
                return Err(bsl_search::SearchError::ExternalBaseline(
                    "workspace baseline is unavailable".to_owned(),
                ));
            };
            let roots = Self::roots_of(&project, &excluded);
            let Some(opened) = bsl_search::lifecycle::with_startup_roots(
                "postgres_remote_overlay",
                roots.entries().map(|(_, path)| path.to_path_buf()).collect(),
                || {
                    Self::open_workspace_overlay_search_engine_fenced(
                        &db_path,
                        lease,
                        stop,
                        embedding_prefixes,
                    )
                },
            )?
            else {
                return Ok(None);
            };
            let mut engine = opened.engine;
            let semantic_failure = opened.semantic_failure;
            let Some(()) = Self::configure_and_declare_baseline(
                &mut engine,
                roots,
                BaselineHashMode::NormalizedChunks,
                true,
                lease,
                stop,
            )?
            else {
                return Ok(None);
            };

            let store = engine.store();
            let Some(()) = Self::startup_apply_checkpointed_value(lease, stop, |checkpoint| {
                match store.clear_workspace_overlay_checkpointed("code", checkpoint) {
                    Ok(std::ops::ControlFlow::Continue(())) => {
                        std::ops::ControlFlow::Continue(Ok(()))
                    }
                    Ok(std::ops::ControlFlow::Break(())) => std::ops::ControlFlow::Break(()),
                    Err(error) => std::ops::ControlFlow::Continue(Err(error)),
                }
            })?
            else {
                return Ok(None);
            };

            // The persisted manifest is deliberately NOT cleared up front: it is
            // immutable for a given snapshot, so it doubles as a warm-boot disk cache.
            // Once the cheap snapshot resolution below confirms the baseline still
            // points at the snapshot the manifest was fetched for, the expensive
            // per-file manifest download from Postgres is skipped entirely. Every
            // failure path clears it instead, so a failed init stays fail-closed.
            let manifest_files = match external_baseline
                .resolve_snapshot(&crate::baseline::uncancellable())
                .map_err(crate::baseline::BaselineCall::into_error)
            {
                Ok(Some((_baseline_ref, snapshot))) => {
                    let cached = store.load_coherent_baseline_manifest().unwrap_or_else(|error| {
                        tracing::debug!(
                            "failed to read the persisted workspace baseline manifest: {error}"
                        );
                        None
                    });
                    let cached = cached.filter(|record| {
                        Self::baseline_manifest_matches_snapshot(record, &snapshot)
                    });
                    match cached {
                        Some(record) => {
                            tracing::info!(
                                snapshot_id = %snapshot.id.0,
                                manifest_files = record.manifest_files,
                                "workspace baseline manifest served from disk cache"
                            );
                            record.manifest_files
                        }
                        None => match external_baseline
                            .load_baseline_manifest(
                                &crate::baseline::uncancellable(),
                                &snapshot.id.0,
                            )
                            .map_err(crate::baseline::BaselineCall::into_error)
                        {
                            Ok(manifest) => {
                                let manifest_files = manifest.files.len();
                                match Self::startup_apply_checkpointed_value(
                                    lease,
                                    stop,
                                    |checkpoint| match store
                                        .save_baseline_manifest_checkpointed(&manifest, checkpoint)
                                    {
                                        Ok(std::ops::ControlFlow::Continue(())) => {
                                            std::ops::ControlFlow::Continue(Ok(()))
                                        }
                                        Ok(std::ops::ControlFlow::Break(())) => {
                                            std::ops::ControlFlow::Break(())
                                        }
                                        Err(error) => std::ops::ControlFlow::Continue(Err(error)),
                                    },
                                ) {
                                    Ok(Some(())) => {}
                                    Ok(None) => return Ok(None),
                                    Err(error) => {
                                        tracing::warn!(
                                            "failed to persist workspace baseline manifest: {error}"
                                        );
                                        Self::clear_baseline_manifest_best_effort(
                                            store, lease, stop,
                                        );
                                        return Err(error);
                                    }
                                }
                                tracing::info!(
                                    snapshot_id = %snapshot.id.0,
                                    manifest_files,
                                    "workspace baseline manifest loaded and persisted"
                                );
                                manifest_files
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "failed to load workspace baseline manifest: {error}"
                                );
                                Self::clear_baseline_manifest_best_effort(store, lease, stop);
                                return Err(error);
                            }
                        },
                    }
                }
                Ok(None) => {
                    tracing::warn!(
                        "workspace baseline manifest unavailable for configured Postgres mode"
                    );
                    Self::clear_baseline_manifest_best_effort(store, lease, stop);
                    return Err(bsl_search::SearchError::ExternalBaseline(
                        "workspace baseline manifest is unavailable".to_owned(),
                    ));
                }
                Err(error) => {
                    tracing::warn!("failed to resolve workspace baseline snapshot: {error}");
                    Self::clear_baseline_manifest_best_effort(store, lease, stop);
                    return Err(error);
                }
            };

            tracing::info!(
                manifest_files,
                "workspace overlay-only baseline initialized; baseline search served from Postgres"
            );

            // Phase A runs HERE, on the still-unpublished engine: the local diff, its hidden
            // paths and the lexical overlay are published WITH the engine instead of waiting for
            // a background pass that used to need the embedder. Phase B is the driver's.
            let Some(startup_overlay) = Self::startup_lexical_overlay(&engine, lease, stop)? else {
                return Ok(None);
            };

            if !graph.validate_workspace_scope() {
                return Err(bsl_search::SearchError::Index(
                    "workspace cache scope changed before search publication".to_owned(),
                ));
            }
            return Ok(Some(WorkspaceSearchInit {
                engine,
                mode: WorkspaceSearchMode::PostgresRemoteOverlay,
                semantic_failure,
                pending_embed: None,
                overlay_init: OverlayInit::RemoteWarmup,
                startup_overlay: Some(startup_overlay),
            }));
        }

        let roots = Self::roots_of(&project, &excluded);
        let Some(opened) = bsl_search::lifecycle::with_startup_roots(
            "sqlite_local",
            roots.entries().map(|(_, path)| path.to_path_buf()).collect(),
            || Self::open_search_engine_fenced(&db_path, lease, stop, embedding_prefixes),
        )?
        else {
            return Ok(None);
        };
        let mut engine = opened.engine;
        let semantic_failure = opened.semantic_failure;

        // A restart with partially embedded code must resume, not re-embed. The deferred
        // embedding pass already selects exactly the NULL-embedding chunks
        // (`load_pending_embedding_documents`), so an interrupted run picks up where it
        // left off regardless of file hashes. Clearing the hashes here would instead force
        // `index_directory_deferred` to DELETE+reinsert those files' chunks with NULL
        // embeddings, throwing away vectors already paid for — the opposite of resume.
        // Changed files are still detected and re-embedded via their content-hash mismatch.

        // Declaring the local mode also clears inherited fingerprint rows: they claim
        // "verified against the manifest", which this mode can neither honour nor refresh —
        // a row surviving the local period would suppress a same-stat edit after a switch
        // back to the same snapshot. A failed clear leaves that lie standing, so the boot
        // fails closed, exactly like the Postgres branch does on its own failed clears.
        let Some(()) = Self::configure_and_declare_baseline(
            &mut engine,
            roots,
            BaselineHashMode::RawFileBytes,
            false,
            lease,
            stop,
        )?
        else {
            return Ok(None);
        };

        // Fused cold-build: the graph owns the startup build decision. When it builds
        // the graph fresh it streams the search chunks (with graph context) from the
        // same parse pass, so this run only has to fill embeddings — no second parse,
        // no graph round-trip. On a warm cache, a missing embedder, or any failure it
        // returns `Standalone` and we fall through to the standalone indexer below.
        if let crate::graph::FusedStartup::Fused(unread_keys) =
            graph.start_workspace_graph(&mut engine, &source_path)
        {
            // FTS chunks and graph context are written; embeddings are still NULL. Hand
            // the engine back immediately so lexical search and the graph go live in
            // minutes, and defer the ~hours-long embedding pass to a background thread
            // on its own connection (see `spawn_workspace_search_init`).
            let pending_embed = Self::embedding_config_with_prefixes(Some(embedding_prefixes))?
                .map(|config| PendingEmbed { db_path: db_path.clone(), config });
            // The fused parse pass ingested files present on disk but never removed rows for a `.bsl`
            // deleted while the daemon was down. Reconcile the store to disk so the overlay baseline
            // truly == working tree before asserting Clean; a walk that could not prove this
            // downgrades to a prime (which never asserts a false clean).
            let Some(overlay_init) =
                Self::reconcile_clean_boot(&mut engine, lease, stop, unread_keys)
            else {
                return Ok(None);
            };
            if !graph.validate_workspace_scope() {
                return Err(bsl_search::SearchError::Index(
                    "workspace cache scope changed before search publication".to_owned(),
                ));
            }
            return Ok(Some(WorkspaceSearchInit {
                engine,
                mode: WorkspaceSearchMode::SqliteLocal,
                semantic_failure,
                pending_embed,
                overlay_init,
                startup_overlay: None,
            }));
        }

        // Standalone path (warm cache, no embedder, or fused fallback). Enrich semantic
        // embeddings with each method's call-graph context when the graph database is
        // already built; if absent (still building) the embeddings are graph-free this
        // run and pick up context on a later reindex.
        if engine.has_semantic() {
            // Keep the validated roots paired with the project comparison through a retry;
            // loading a second snapshot after the graph read can select another composition.
            let graph_project =
                crate::graph::ProjectSnapshot::load_excluding(workspace_root, &excluded);
            let current = Self::boot_graph_generation(
                graph,
                &graph_project,
                lease,
                stop,
                graph_retry_budget,
            )?;
            if stop.is_stopped() || lease.is_released() || lease.is_superseded() {
                return Ok(None);
            }
            match current {
                None => {
                    tracing::warn!(
                        "graph database is not current for the live project; \
                         embeddings without graph context"
                    );
                }
                Some(generation) => {
                    engine.set_graph_context_provider(Arc::new(
                        crate::graph_query::GraphDbContextProvider::new(
                            graph.store().clone(),
                            generation,
                            graph_project.search_roots.as_ref(),
                            Some(graph.owed_context_marks()),
                        ),
                    ));
                    tracing::info!("graph-enriched embeddings enabled");
                }
            }
        }

        if engine.has_semantic() {
            // Same publish-early contract as the fused path, for the rare standalone
            // semantic cold start (fused build failed but an embedder is configured):
            // write FTS + chunks + graph context synchronously but WITHOUT embeddings (no
            // HTTP) so the engine publishes within minutes, then defer the hours-long
            // embedding to the background pass instead of blocking publication on a
            // synchronous `index_directory`. The graph context set above is persisted with
            // the chunks, so the deferred vectors are graph-enriched just as
            // `index_directory` would have produced.
            let unread_keys = match engine.index_directory_deferred_fenced(&source_path, |apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }) {
                Ok(bsl_search::FenceOutcome::Applied(ingest)) => {
                    if ingest.indexed > 0 {
                        tracing::info!(
                            indexed = ingest.indexed,
                            "FTS + graph context written; embedding deferred"
                        );
                    }
                    ingest.unread_keys
                }
                Ok(bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released) => {
                    return Ok(None);
                }
                Ok(bsl_search::FenceOutcome::TransientRefusal) => {
                    unreachable!("startup_apply retries transient refusals")
                }
                Err(error) => return Err(error),
            };

            // Schedule the background pass only when chunks actually lack vectors. A warm
            // restart has none pending, so it stays `Ready` with no transient downgrade.
            let chunks_result = engine.chunk_count();
            let embeddings_result = engine.embedding_count_by_collection("code");
            engine.observe_semantic_boot_coverage(
                chunks_result.as_ref().ok().copied(),
                embeddings_result.as_ref().ok().copied(),
            );
            let code_chunks = chunks_result.unwrap_or(0);
            let code_embeddings = embeddings_result.unwrap_or(0);
            let pending_embed = (code_chunks > code_embeddings)
                .then(|| Self::embedding_config_with_prefixes(Some(embedding_prefixes)))
                .transpose()?
                .flatten()
                .map(|config| PendingEmbed { db_path: db_path.clone(), config });

            // `index_directory_deferred` above re-ingested every file whose content hash changed
            // (incl. edits made while the daemon was down) but did not remove rows for a `.bsl`
            // deleted while down. Reconcile the store to disk so the overlay baseline == working tree
            // before asserting Clean; a walk that could not prove this downgrades to a prime.
            let Some(overlay_init) =
                Self::reconcile_clean_boot(&mut engine, lease, stop, unread_keys)
            else {
                return Ok(None);
            };
            if !graph.validate_workspace_scope() {
                return Err(bsl_search::SearchError::Index(
                    "workspace cache scope changed before search publication".to_owned(),
                ));
            }
            return Ok(Some(WorkspaceSearchInit {
                engine,
                mode: WorkspaceSearchMode::SqliteLocal,
                semantic_failure,
                pending_embed,
                overlay_init,
                startup_overlay: None,
            }));
        }

        // FTS-only branch (no embedder configured — the common local dev setup). A cold store (no
        // chunks yet) gets a full walk+hash ingest; a warm store with existing chunks skips
        // re-indexing entirely, so it is NOT reconciled against files EDITED while the daemon was
        // down and must prime for those. Either way the index step never removes rows for files
        // DELETED while down, so both sub-branches reconcile the store to disk here (removing gone
        // rows); only the cold, freshly-ingested-and-reconciled sub-branch may then assert Clean.
        let overlay_init = if engine.chunk_count().unwrap_or(0) == 0 {
            tracing::info!(?source_path, "building FTS index from source files");
            let unread_keys = match engine.index_directory_fts_fenced(&source_path, |apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }) {
                Ok(bsl_search::FenceOutcome::Applied(ingest)) => {
                    tracing::info!(indexed = ingest.indexed, "FTS index built");
                    ingest.unread_keys
                }
                Ok(bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released) => {
                    return Ok(None);
                }
                Ok(bsl_search::FenceOutcome::TransientRefusal) => {
                    unreachable!("startup_apply retries transient refusals")
                }
                Err(error) => return Err(error),
            };
            let Some(overlay_init) =
                Self::reconcile_clean_boot(&mut engine, lease, stop, unread_keys)
            else {
                return Ok(None);
            };
            overlay_init
        } else {
            // Warm store: prime handles the while-down EDITS; the reconcile still removes rows for
            // files DELETED while down (a prime only hides them lazily and never from the store).
            // A root DECLARED while down is neither: it has no rows to refresh and no rows to
            // remove, so the skip is taken per root and only the unindexed ones are ingested.
            match engine.index_unindexed_roots_fts_fenced(|apply| {
                Self::startup_apply_checkpointed(lease, stop, apply)
            }) {
                Ok(bsl_search::FenceOutcome::Applied(indexed)) if indexed > 0 => {
                    tracing::info!(
                        indexed,
                        "indexed a source root declared while the daemon was down"
                    )
                }
                Ok(bsl_search::FenceOutcome::Applied(_)) => {}
                Ok(bsl_search::FenceOutcome::Superseded | bsl_search::FenceOutcome::Released) => {
                    return Ok(None);
                }
                Ok(bsl_search::FenceOutcome::TransientRefusal) => {
                    unreachable!("startup_apply retries transient refusals")
                }
                Err(error) => return Err(error),
            }
            if Self::reconcile_boot_store_with_disk_fenced(
                &mut engine,
                lease,
                stop,
                &mut Vec::new(),
            )
            .is_none()
            {
                return Ok(None);
            }
            OverlayInit::Prime
        };

        if !graph.validate_workspace_scope() {
            return Err(bsl_search::SearchError::Index(
                "workspace cache scope changed before search publication".to_owned(),
            ));
        }
        Ok(Some(WorkspaceSearchInit {
            engine,
            mode: WorkspaceSearchMode::SqliteLocal,
            semantic_failure,
            pending_embed: None,
            overlay_init,
            startup_overlay: None,
        }))
    }

    /// The unmanaged boot for tests outside this module: the engine plus the startup overlay
    /// verdict, with the production init struct's fields left private.
    #[cfg(test)]
    pub(crate) fn init_workspace_search_engine_for_test(
        workspace_root: &std::path::Path,
        mode: WorkspaceSearchMode,
        external_baseline: Option<Arc<ExternalBaselineService>>,
    ) -> Option<(SearchEngine, Option<OverlayWarmupState>)> {
        Self::init_workspace_search_engine_unmanaged(
            workspace_root,
            None,
            mode,
            external_baseline,
            &GraphState::disabled(),
        )
        .map(|init| (init.engine, init.startup_overlay))
    }

    #[cfg(test)]
    pub(in crate::state) fn init_workspace_search_engine_unmanaged(
        workspace_root: &std::path::Path,
        watch: Option<(&WorkspaceChangeHub, crate::state::sync::WatchWaitPolicy)>,
        mode: WorkspaceSearchMode,
        external_baseline: Option<Arc<ExternalBaselineService>>,
        graph: &GraphState,
    ) -> Option<WorkspaceSearchInit> {
        Self::init_workspace_search_engine(
            workspace_root,
            watch,
            mode,
            external_baseline,
            graph,
            &crate::workspace_lease::WorkspaceLease::unmanaged(),
            &crate::state::OwnerStop::default(),
            &crate::state::types::EmbeddingPrefixes::default(),
            Self::embedding_publish_retry_budget(),
        )
        .ok()
        .flatten()
    }
}
