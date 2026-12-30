use super::acquire::{engine_lock_poisoned_error, try_acquire_engine};
use super::gating::{
    ensure_workspace_baseline_runtime_ready, ensure_workspace_search_allowed,
    external_baseline_mcp_error,
};
use super::types::{
    direct_search_initial_window, direct_search_max_window, AcquireFailure, CodeHits,
    DirectResolve, DirectResult, SearchFailure, SemanticUnavailable,
    DIRECT_SEARCH_MAX_REFILL_ROUNDS,
};
use super::wait::{embed_unless_cancelled, Withdrawn};
use crate::baseline::{BaselineCall, ConfiguredBaselineStatus, ExternalBaselineService};
use crate::state::{SemanticRuntimeStatus, WorkspaceSearchMode};
use bsl_search::{
    merge_context_for_collection, merge_semantic, SearchEngine, SearchHit, SemanticHit,
};
use rmcp::ErrorData as McpError;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Produce semantic (pgvector) code hits, separated from presentation. Hard policy/terminal
/// failures are `Err`; a still-warming index is `Pending`; a semantic shortfall that
/// `hybrid_code` can degrade past is `Unavailable`.
#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "semantic search has the lexical inputs plus its runtime status; a one-use context struct would only rename them"
)]
pub(super) fn semantic_code_hits(
    engine: &crate::state::SharedSearchEngine,
    cancel: &CancellationToken,
    semantic_runtime: &Arc<Mutex<SemanticRuntimeStatus>>,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    query: &str,
    limit: usize,
) -> Result<CodeHits, SearchFailure> {
    semantic_code_hits_with_snapshot(
        engine,
        cancel,
        semantic_runtime,
        workspace_search_mode,
        configured_baseline,
        external_baseline,
        query,
        limit,
        None,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "semantic search has the lexical inputs plus its runtime status and optional pinned snapshot from the lexical half of hybrid search"
)]
pub(super) fn semantic_code_hits_with_snapshot(
    engine: &crate::state::SharedSearchEngine,
    cancel: &CancellationToken,
    semantic_runtime: &Arc<Mutex<SemanticRuntimeStatus>>,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    query: &str,
    limit: usize,
    pinned_snapshot: Option<bsl_search::Snapshot>,
) -> Result<CodeHits, SearchFailure> {
    let Ok(_disk_read) = engine.disk_gate.try_read() else {
        if engine.disk_gate.recovery_required() {
            return Err(McpError::internal_error(
                crate::diagnostics_state::DISK_RECOVERY_REQUIRED,
                Some(serde_json::json!({"recovery_required": true, "retry": false})),
            )
            .into());
        }
        return Ok(CodeHits::Pending(
            "Workspace filesystem transaction is in progress; retry shortly.".to_owned(),
        ));
    };
    ensure_workspace_search_allowed(configured_baseline)?;
    ensure_workspace_baseline_runtime_ready(
        workspace_search_mode.clone(),
        configured_baseline,
        external_baseline.as_ref(),
    )?;
    let semantic_runtime = semantic_runtime
        .lock()
        .map_err(|e| McpError::internal_error(format!("semantic runtime lock error: {e}"), None))?
        .clone();
    let guard = match try_acquire_engine(engine, cancel) {
        Ok(g) => g,
        Err(AcquireFailure::Poisoned) => return Err(engine_lock_poisoned_error().into()),
        Err(AcquireFailure::Cancelled) => return Err(SearchFailure::Cancelled),
        Err(AcquireFailure::TimedOut) => {
            return Ok(CodeHits::Pending(
                "Semantic search is busy (a long operation is holding the index). Lexical search is available in the meantime."
                    .to_owned(),
            ));
        }
    };
    {
        let Some(engine) = guard.as_ref() else {
            return Ok(CodeHits::NoIndex);
        };

        if let Some(failure) = semantic_runtime.embedding_failure() {
            return Ok(CodeHits::Unavailable(SemanticUnavailable::EmbeddingFailed(failure)));
        }
        if let SemanticRuntimeStatus::Failed(_) | SemanticRuntimeStatus::Stopped = semantic_runtime
        {
            // One answer for both: the semantic runtime is not there. A stopped pass is not a
            // failure, but to a caller it is the same absence, and it earns no reason code of
            // its own.
            return Ok(CodeHits::Unavailable(SemanticUnavailable::RuntimeFailed));
        }

        // The fused engine is published before its vectors exist. Degrade to lexical until
        // the background pass swaps in a populated index, rather than searching the empty
        // one and reporting a silent zero.
        if let SemanticRuntimeStatus::Indexing = semantic_runtime {
            return Ok(CodeHits::Pending(
                "RAG semantic index is still building; lexical search is available in the meantime."
                    .to_owned(),
            ));
        }

        if !engine.has_semantic() {
            return Ok(CodeHits::Unavailable(SemanticUnavailable::NotConfigured));
        }

        // The overlay's semantic half is built in the background. Until it is finished, a query
        // embed would pay the remote round-trip for vectors that cannot yet cover the local
        // edits, while the lexical answer is already complete for them. This is checked before
        // the embed and covers the whole window after a point publication, not only an active
        // pass: the debt itself is the evidence.
        if matches!(workspace_search_mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
            let pending = matches!(semantic_runtime, SemanticRuntimeStatus::OverlaySyncing)
                || engine
                    .try_workspace_overlay_retry_signals()
                    .map(|signals| {
                        !signals.initialized
                            || signals.needs_full_rescan
                            || signals.pending_dirty_paths > 0
                            || signals.unread_keys > 0
                            || signals.unembedded_entries > 0
                    })
                    // A contended cache lock proves nothing is caught up; refusing the embed is
                    // the only answer that cannot hide an unpaid debt.
                    .unwrap_or(true);
            if pending {
                return Ok(CodeHits::Unavailable(SemanticUnavailable::OverlayPending));
            }
        }

        // SQLite can still serve lexical rows when a persisted profile claim belongs to a
        // different embedding input. Its native vector index is then intentionally empty;
        // refuse before embedding the query so an empty semantic result cannot look complete.
        // The store compatibility check keeps unclaimed legacy wire-model caches accepted.
        if matches!(&workspace_search_mode, WorkspaceSearchMode::SqliteLocal)
            && !engine.embedding_profile_matches().unwrap_or(false)
        {
            return Ok(CodeHits::Unavailable(SemanticUnavailable::IdentityMismatch(
                "semantic skipped: stored vectors do not match the current embedding profile; \
                 restore the matching profile or rebuild the local semantic index"
                    .to_owned(),
            )));
        }

        // Best-effort identity gate, kept under the guard and *before* the embed: the reader's
        // query vectors are only comparable against the baseline's stored vectors if both were
        // produced by the same embedding model/dimension. A mismatch means the embed could never
        // match, so checking it here (cheap) avoids paying for a wasted ~1.4s query embed. On a
        // mismatch, name the exact reason (and the knobs to fix it) instead of silently returning
        // lexical-only. A baseline with no recorded identity, or a read error, falls through to the
        // existing behavior rather than hard-failing. A cancelled wait is the one answer that
        // does NOT fall through: the caller is gone, and the guard goes with it.
        if let Some(source) = external_baseline.as_ref() {
            match source.embedding_identity(cancel) {
                Ok(Some((baseline_model, baseline_dim))) => {
                    let reader_model = engine.embedding_storage_identity().unwrap_or("unset");
                    let reader_dim = engine.embedding_dimension();
                    if reader_model != baseline_model || reader_dim != Some(baseline_dim) {
                        let reader_dim = reader_dim
                            .map(|dim| dim.to_string())
                            .unwrap_or_else(|| "unset".to_owned());
                        let msg = format!(
                            "semantic skipped: this baseline was indexed with model \
                             '{baseline_model}' (dim {baseline_dim}), but the reader is configured \
                             with model '{reader_model}' (dim {reader_dim}); set \
                             EMBEDDING_MODEL/EMBEDDING_DIM (or [search.baseline.embedding] in \
                             bsl-analyzer.toml) to match and restart"
                        );
                        return Ok(CodeHits::Unavailable(SemanticUnavailable::IdentityMismatch(
                            msg,
                        )));
                    }
                }
                Ok(None) => {}
                Err(BaselineCall::Withdrawn) => return Err(SearchFailure::Cancelled),
                Err(BaselineCall::Failed(error)) => {
                    tracing::debug!(
                        "failed to read baseline embedding identity for validation: {error}"
                    );
                }
            }
        }
    }

    // Capture everything needed from the engine while holding the guard, then drop it so the
    // ~1.4s embed does not serialize every concurrent search on the single engine Mutex.
    // `model_id` and `dim` are captured here so `resolve_direct_semantic` (called lock-free
    // below) can gate baseline readiness without re-acquiring the engine.
    //
    // These captures cannot go stale across the unlocked embed window: the engine's embedding
    // identity (embedder/model/dimension) is fixed for the life of the process — built once from
    // the startup env config and never reconfigured. The only runtime mutation under the engine
    // lock is `set_vector_index` (the background pass swapping in the populated index, built from
    // the same config), which preserves model and dimension. So the captured embedder/model_id/dim
    // stay consistent with the engine the second guard sees. (If a model-reconfiguration path is
    // ever added, re-validate identity under the second guard.) The root table is not among them:
    // a live transition replaces it, so it is read under the second guard, beside the hits.
    let (embedder, model_id, dim) = {
        let engine = guard.as_ref().expect("checked is_none above");
        (
            engine.embedder_clone(),
            engine.embedding_storage_identity().map(str::to_owned),
            engine.embedding_dimension(),
        )
    };
    drop(guard);

    let Some(embedder) = embedder else {
        return Ok(CodeHits::Unavailable(SemanticUnavailable::NotConfigured));
    };

    // Resolve external baseline readiness BEFORE embedding. The snapshot actor round-trip is
    // cheap and needs no engine lock; the embed (~1.4s) must not fire on a not-ready baseline
    // (it would be wasted, and the caller would receive EmbedderUnavailable instead of the
    // correct BaselineNotReady). `resolve_direct_semantic` uses the model_id/dim captured above.
    let resolved_baseline: Option<DirectResolve> = if let Some(ref source) = external_baseline {
        let resolve_start = std::time::Instant::now();
        let r = resolve_direct_semantic(source, cancel, model_id.as_deref(), dim, pinned_snapshot);
        tracing::debug!(
            elapsed_ms = resolve_start.elapsed().as_millis() as u64,
            "search.code: resolve_direct_semantic"
        );
        match r {
            DirectResolve::Terminal(e) => return Err(external_baseline_mcp_error(&e).into()),
            DirectResolve::Cancelled => return Err(SearchFailure::Cancelled),
            DirectResolve::Unavailable => {
                // Baseline not ready: the PostgresRemoteOverlay mode has no local fallback.
                if matches!(workspace_search_mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
                    return Ok(CodeHits::Unavailable(SemanticUnavailable::BaselineNotReady));
                }
                None // Non-Postgres: continue to the local path without embedding for baseline.
            }
            r @ DirectResolve::Ready { .. } => Some(r),
        }
    } else {
        // No external baseline: PostgresRemoteOverlay requires one.
        if matches!(workspace_search_mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
            return Ok(CodeHits::Unavailable(SemanticUnavailable::BaselineRequired));
        }
        None
    };

    // Embed lock-free now that readiness is confirmed (either baseline Ready or local path).
    let embed_start = std::time::Instant::now();
    let embed_result = match embed_unless_cancelled(embedder, query, cancel) {
        Ok(result) => result,
        Err(Withdrawn) => return Err(SearchFailure::Cancelled),
    };
    tracing::debug!(
        elapsed_ms = embed_start.elapsed().as_millis() as u64,
        query_len = query.len(),
        "search.code: embedder.embed (off-lock)"
    );
    let query_embedding = match embed_result {
        Ok(vector) => vector,
        // The query embed is a request-time call to a remote embedder on the hot path of every
        // search. When it times out or transiently fails, degrade to the lexical hits the caller
        // already has rather than failing the whole tool. A non-embedder error means something
        // structural is broken, which is worth surfacing as a hard error.
        Err(error) if error.embedding_failure().is_some() => {
            let failure = error.embedding_failure().unwrap();
            warn!(%failure, "semantic: query embed failed, degrading to lexical");
            return Ok(CodeHits::Unavailable(SemanticUnavailable::EmbeddingFailed(failure)));
        }
        Err(e) => return Err(McpError::internal_error(format!("search error: {e}"), None).into()),
    };

    // Re-acquire the lock for the now-fast search. The engine may have changed while unlocked, so
    // re-check the readiness conditions that gate a semantic search.
    let guard = match try_acquire_engine(engine, cancel) {
        Ok(g) => g,
        Err(AcquireFailure::Poisoned) => return Err(engine_lock_poisoned_error().into()),
        Err(AcquireFailure::Cancelled) => return Err(SearchFailure::Cancelled),
        Err(AcquireFailure::TimedOut) => {
            return Ok(CodeHits::Pending(
                "Semantic search is busy (a long operation is holding the index). Lexical search is available in the meantime."
                    .to_owned(),
            ));
        }
    };
    let Some(engine) = guard.as_ref() else {
        return Ok(CodeHits::NoIndex);
    };
    if !engine.has_semantic() {
        return Ok(CodeHits::Unavailable(SemanticUnavailable::NotConfigured));
    }
    let roots = engine.workspace_roots().cloned();

    if let Some(DirectResolve::Ready { snapshot, model_id: ref mid, dim: d }) = resolved_baseline {
        // `external_baseline` is still live (the Arc was not consumed); borrow the service for
        // the search call.
        let source = external_baseline.as_ref().expect("resolved_baseline=Some implies Some");
        let direct_start = std::time::Instant::now();
        let direct =
            run_direct_semantic(engine, source, cancel, &snapshot, mid, d, &query_embedding, limit);
        tracing::debug!(
            elapsed_ms = direct_start.elapsed().as_millis() as u64,
            "search.code: run_direct_semantic (under lock)"
        );
        match direct {
            DirectResult::Found(hits) => {
                return Ok(CodeHits::Ready { hits, roots, overlay: None });
            }
            DirectResult::Terminal(error) => {
                return Err(external_baseline_mcp_error(&error).into());
            }
            DirectResult::Cancelled => return Err(SearchFailure::Cancelled),
            DirectResult::Unavailable => {
                if matches!(workspace_search_mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
                    return Ok(CodeHits::Unavailable(SemanticUnavailable::BaselineNotReady));
                }
                // Non-Postgres: fall through to local search.
            }
        }
    }

    if matches!(workspace_search_mode, WorkspaceSearchMode::PostgresRemoteOverlay) {
        return Ok(CodeHits::Unavailable(SemanticUnavailable::BaselineRequired));
    }

    match engine.search_with_embedding_read_only(&query_embedding, limit, Some("code")) {
        Ok(hits) => Ok(CodeHits::Ready { hits, roots, overlay: None }),
        Err(e) => Err(McpError::internal_error(format!("search error: {e}"), None).into()),
    }
}

/// Check whether the external baseline can serve a semantic search — without embedding the query.
///
/// Called lock-free, between the two engine-guard acquisitions in `semantic_code_hits`, so a
/// not-ready baseline aborts before the ~1.4s query embed fires.
fn resolve_direct_semantic(
    source: &ExternalBaselineService,
    cancel: &CancellationToken,
    model_id: Option<&str>,
    dim: Option<usize>,
    pinned_snapshot: Option<bsl_search::Snapshot>,
) -> DirectResolve {
    let snapshot = if let Some(snapshot) = pinned_snapshot {
        snapshot
    } else {
        match source.resolve_snapshot(cancel) {
            Ok(Some((_, s))) => s,
            Ok(None) => return DirectResolve::Unavailable,
            Err(BaselineCall::Withdrawn) => return DirectResolve::Cancelled,
            Err(BaselineCall::Failed(e)) => {
                if e.is_terminal() {
                    warn!("direct semantic: terminal snapshot resolution error: {e}");
                    return DirectResolve::Terminal(e);
                }
                warn!("direct semantic: snapshot resolution failed: {e}");
                return DirectResolve::Unavailable;
            }
        }
    };
    let Some(model_id) = model_id else {
        return DirectResolve::Unavailable;
    };
    let Some(dim) = dim else {
        return DirectResolve::Unavailable;
    };
    DirectResolve::Ready { snapshot, model_id: model_id.to_owned(), dim }
}

/// Execute the external baseline semantic search with a precomputed query vector.
///
/// Called under the engine lock after [`resolve_direct_semantic`] confirmed readiness and the
/// embed completed. The snapshot and model identity were resolved in the lock-free phase and are
/// passed in directly; no second `resolve_snapshot` call is made.
#[allow(
    clippy::too_many_arguments,
    reason = "the resolved identity travels as the separate values the actor call takes"
)]
fn run_direct_semantic(
    engine: &SearchEngine,
    source: &ExternalBaselineService,
    cancel: &CancellationToken,
    snapshot: &bsl_search::Snapshot,
    model_id: &str,
    dim: usize,
    query_embedding: &[f32],
    limit: usize,
) -> DirectResult {
    let (overlay_hits, hidden_paths) = match engine
        .workspace_overlay_semantic_hits_with_embedding_read_only(query_embedding, limit)
    {
        Ok(r) => r,
        Err(e) => {
            warn!("direct semantic: overlay query failed: {e}");
            return DirectResult::Unavailable;
        }
    };
    let overlay_semantic: Vec<SemanticHit> =
        overlay_hits.iter().map(SearchHit::to_semantic).collect();
    merge_direct_semantic_with_refill(
        &overlay_semantic,
        &hidden_paths,
        cancel,
        limit,
        |fetch_limit| {
            source.semantic_search(
                cancel,
                snapshot.id.0.as_str(),
                query_embedding,
                model_id,
                dim,
                Some("code"),
                fetch_limit,
            )
        },
    )
}

fn merge_direct_semantic_with_refill<F>(
    overlay_hits: &[SemanticHit],
    hidden_paths: &HashSet<bsl_search::FileKey>,
    cancel: &CancellationToken,
    limit: usize,
    mut fetch_baseline: F,
) -> DirectResult
where
    F: FnMut(usize) -> Result<Vec<SemanticHit>, BaselineCall>,
{
    let context = merge_context_for_collection(hidden_paths, "code");
    let mut fetch_limit = direct_search_initial_window(limit);
    let max_fetch_limit = direct_search_max_window(limit);
    let mut previous_baseline_count = 0usize;
    let mut best = Vec::new();

    for _ in 0..DIRECT_SEARCH_MAX_REFILL_ROUNDS {
        // Between rounds: the round itself waits on the actor under this token, so this
        // only covers a cancellation that landed while the last answer was being merged.
        if cancel.is_cancelled() {
            return DirectResult::Cancelled;
        }
        let baseline_hits = match fetch_baseline(fetch_limit) {
            Ok(hits) => hits,
            Err(BaselineCall::Withdrawn) => return DirectResult::Cancelled,
            Err(BaselineCall::Failed(e)) => {
                if e.is_terminal() {
                    warn!("direct semantic: terminal serving query error: {e}");
                    return DirectResult::Terminal(e);
                }
                warn!("direct semantic: serving query failed: {e}");
                return DirectResult::Unavailable;
            }
        };

        best = merge_semantic(&baseline_hits, overlay_hits, &context, limit)
            .into_iter()
            .map(SearchHit::from_merged)
            .collect();

        if best.len() >= limit {
            return DirectResult::Found(best);
        }

        let baseline_count = baseline_hits.len();
        if baseline_count < fetch_limit || baseline_count <= previous_baseline_count {
            return DirectResult::Found(best);
        }

        previous_baseline_count = baseline_count;
        if fetch_limit >= max_fetch_limit {
            return DirectResult::Found(best);
        }

        let next_fetch_limit = fetch_limit.saturating_mul(2).min(max_fetch_limit);
        if next_fetch_limit == fetch_limit {
            return DirectResult::Found(best);
        }
        fetch_limit = next_fetch_limit;
    }

    DirectResult::Found(best)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::semantic_hit;
    use super::super::types::{CodeHits, DirectResult, SemanticUnavailable};
    use super::{merge_direct_semantic_with_refill, semantic_code_hits};
    use crate::state::{SemanticRuntimeStatus, WorkspaceSearchMode};
    use bsl_search::{Chunk, ChunkKind, EmbedderConfig, SearchConfig, SearchEngine, Store};
    use rusqlite::Connection;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    #[test]
    fn direct_semantic_refill_recovers_results_hidden_by_overlay() {
        let hidden_paths = HashSet::from([
            bsl_search::FileKey::configuration("src/hidden1.bsl"),
            bsl_search::FileKey::configuration("src/hidden2.bsl"),
            bsl_search::FileKey::configuration("src/hidden3.bsl"),
            bsl_search::FileKey::configuration("src/hidden4.bsl"),
            bsl_search::FileKey::configuration("src/hidden5.bsl"),
            bsl_search::FileKey::configuration("src/hidden6.bsl"),
            bsl_search::FileKey::configuration("src/hidden7.bsl"),
            bsl_search::FileKey::configuration("src/hidden8.bsl"),
            bsl_search::FileKey::configuration("src/hidden9.bsl"),
        ]);
        let baseline = vec![
            semantic_hit("src/hidden1.bsl", "Hidden1", 1.00),
            semantic_hit("src/hidden2.bsl", "Hidden2", 0.99),
            semantic_hit("src/hidden3.bsl", "Hidden3", 0.98),
            semantic_hit("src/hidden4.bsl", "Hidden4", 0.97),
            semantic_hit("src/hidden5.bsl", "Hidden5", 0.96),
            semantic_hit("src/hidden6.bsl", "Hidden6", 0.95),
            semantic_hit("src/hidden7.bsl", "Hidden7", 0.94),
            semantic_hit("src/hidden8.bsl", "Hidden8", 0.93),
            semantic_hit("src/hidden9.bsl", "Hidden9", 0.92),
            semantic_hit("src/visible1.bsl", "Visible1", 0.91),
            semantic_hit("src/visible2.bsl", "Visible2", 0.90),
            semantic_hit("src/visible3.bsl", "Visible3", 0.89),
        ];
        let mut requested_limits = Vec::new();

        let result = merge_direct_semantic_with_refill(
            &[],
            &hidden_paths,
            &tokio_util::sync::CancellationToken::new(),
            3,
            |fetch_limit| {
                requested_limits.push(fetch_limit);
                Ok(baseline.iter().take(fetch_limit).cloned().collect())
            },
        );

        let DirectResult::Found(hits) = result else {
            panic!("expected semantic refill to produce hits");
        };
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits.iter().map(|hit| hit.file_path.as_str()).collect::<Vec<_>>(),
            vec!["src/visible1.bsl", "src/visible2.bsl", "src/visible3.bsl"]
        );
        assert_eq!(requested_limits, vec![9, 18]);
    }

    #[test]
    fn semantic_core_reports_unavailable_when_runtime_failed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("workspace-search.db");
        let engine = crate::state::shared_engine(Some(SearchEngine::fts_only(&db_path).unwrap()));
        let outcome = semantic_code_hits(
            &engine,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("overlay sync failed".to_owned()))),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();

        assert!(matches!(outcome, CodeHits::Unavailable(SemanticUnavailable::RuntimeFailed)));
    }

    /// With the overlay's semantic half unfinished, the query is refused BEFORE the embed: the
    /// unreachable endpoint would otherwise turn the answer into an embedding failure instead of
    /// the honest "warmup pending", and would pay a remote round-trip for vectors that cannot yet
    /// cover the local edits. A clean overlay lets the same call through to the baseline check.
    #[test]
    fn overlay_debt_refuses_the_query_embed_before_it_happens() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(workspace.join("Changed.bsl"), "Процедура Правка()\nКонецПроцедуры")
            .unwrap();
        let db_path = workspace.join("workspace-search.db");
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(8),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            ..SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        let shared = crate::state::shared_engine(Some(engine));
        // The policy gate above this one needs a configured baseline; a non-postgres selection
        // passes it so the overlay gate is what the assertions below observe.
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };

        let pending = semantic_code_hits(
            &shared,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::OverlaySyncing)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();
        assert!(
            matches!(pending, CodeHits::Unavailable(SemanticUnavailable::OverlayPending)),
            "a syncing overlay refuses the query embed"
        );

        // The debt itself (an overlay that was never built) is enough, even with a `Ready` runtime.
        let debt = semantic_code_hits(
            &shared,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();
        assert!(matches!(debt, CodeHits::Unavailable(SemanticUnavailable::OverlayPending)));

        // Control: the same call over a published, debt-free overlay reaches the baseline check
        // (which answers `BaselineRequired` here — no external baseline actor is wired).
        shared.lock().unwrap().as_ref().unwrap().initialize_workspace_overlay_clean().unwrap();
        let clean = semantic_code_hits(
            &shared,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();
        assert!(
            matches!(clean, CodeHits::Unavailable(SemanticUnavailable::BaselineRequired)),
            "the gate must let a caught-up overlay through"
        );
    }

    /// The gate must cover EVERY debt the overlay can owe, not only the two the ordering test
    /// happens to create: a query is refused while the overlay is uninitialized, carries unread
    /// keys, needs a full rescan, still has point marks, or still owes vectors.
    #[test]
    fn every_overlay_debt_refuses_the_query_embed() {
        use bsl_search::{BaselineHashMode, FileKey, PublishOutcome};
        use std::ops::ControlFlow;

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(8),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            ..SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&workspace.join("workspace-search.db"), config).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        let shared = crate::state::shared_engine(Some(engine));
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };
        let ask = || {
            semantic_code_hits(
                &shared,
                &tokio_util::sync::CancellationToken::new(),
                &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
                WorkspaceSearchMode::PostgresRemoteOverlay,
                Some(&configured),
                None,
                "обработка проведения документа",
                10,
            )
            .unwrap()
        };
        let signals =
            || shared.lock().unwrap().as_ref().unwrap().workspace_overlay_retry_signals().unwrap();
        let publish_lexically = || {
            let guard = shared.lock().unwrap();
            let engine = guard.as_ref().unwrap();
            let dirty = engine.workspace_overlay_publication_baseline().unwrap();
            let warm = engine.workspace_overlay_embedding_cache_snapshot().unwrap();
            let planned = SearchEngine::plan_workspace_overlay_standalone(
                engine.db_path(),
                None,
                engine.workspace_roots().unwrap(),
                true,
                BaselineHashMode::NormalizedChunks,
                warm,
                None,
                &dirty.retry_distrusted(),
            )
            .unwrap();
            let (plan, cached, failure) = planned.into_parts();
            assert!(failure.is_none());
            let mut staged =
                engine.stage_workspace_overlay_lexical_publication(plan, cached, &dirty).unwrap();
            let outcome = engine
                .apply_staged_workspace_overlay_lexical_publication(&mut staged, &mut || {
                    ControlFlow::Continue(())
                });
            assert!(matches!(outcome, ControlFlow::Continue(Ok(PublishOutcome::Applied { .. }))));
        };

        // Never built: every change on disk is owed and none of it is counted.
        assert!(!signals().initialized);
        assert!(matches!(ask(), CodeHits::Unavailable(SemanticUnavailable::OverlayPending)));

        // Control: a published, debt-free overlay lets the same call through to the baseline
        // check, so `OverlayPending` above is the debt and not a blanket refusal.
        shared.lock().unwrap().as_ref().unwrap().initialize_workspace_overlay_clean().unwrap();
        assert!(matches!(ask(), CodeHits::Unavailable(SemanticUnavailable::BaselineRequired)));

        // Vectors still owed by a published lexical overlay.
        std::fs::write(workspace.join("Edit.bsl"), "Процедура Правка()\nКонецПроцедуры").unwrap();
        publish_lexically();
        let owed = signals();
        assert!(owed.initialized, "the lexical half published");
        assert!(owed.unembedded_entries > 0, "the semantic half is owed: {owed:?}");
        assert_eq!(owed.pending_dirty_paths, 0, "no point mark is outstanding: {owed:?}");
        assert!(matches!(ask(), CodeHits::Unavailable(SemanticUnavailable::OverlayPending)));

        // A point mark is debt the query path must not paper over either.
        shared.lock().unwrap().as_ref().unwrap().initialize_workspace_overlay_clean().unwrap();
        shared
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .mark_workspace_key_dirty(FileKey::configuration("Touched.bsl"))
            .unwrap();
        let marked = signals();
        assert!(marked.initialized && marked.unembedded_entries == 0, "{marked:?}");
        assert_eq!(marked.pending_dirty_paths, 1, "{marked:?}");
        assert!(matches!(ask(), CodeHits::Unavailable(SemanticUnavailable::OverlayPending)));
    }

    /// A scan that could not read everything withheld its removals and left keys unread: both are
    /// overlay debt, and the query refuses to embed over either.
    #[cfg(unix)]
    #[test]
    fn an_unclean_scan_refuses_the_query_embed() {
        use bsl_search::BaselineHashMode;
        use std::ops::ControlFlow;
        use std::os::unix::fs::PermissionsExt;

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        // Two different scan debts: a file the walk saw but could not read (`unread_keys`) and
        // a subtree the walk could not even enter (an unclean scan, so removals are withheld).
        let hidden_file = workspace.join("Hidden.bsl");
        std::fs::write(&hidden_file, "Процедура Скрытая()\nКонецПроцедуры").unwrap();
        let closed = workspace.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("Deeper.bsl"), "Процедура Глубокая()\nКонецПроцедуры").unwrap();
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(8),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            ..SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&workspace.join("workspace-search.db"), config).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        let shared = crate::state::shared_engine(Some(engine));
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };

        std::fs::set_permissions(&hidden_file, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&closed).is_ok() || std::fs::read_to_string(&hidden_file).is_ok() {
            // Running as root: permissions cannot hide anything.
            std::fs::set_permissions(&hidden_file, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        {
            let guard = shared.lock().unwrap();
            let engine = guard.as_ref().unwrap();
            let dirty = engine.workspace_overlay_publication_baseline().unwrap();
            let warm = engine.workspace_overlay_embedding_cache_snapshot().unwrap();
            let planned = SearchEngine::plan_workspace_overlay_standalone(
                engine.db_path(),
                None,
                engine.workspace_roots().unwrap(),
                true,
                BaselineHashMode::NormalizedChunks,
                warm,
                None,
                &dirty.retry_distrusted(),
            )
            .unwrap();
            let (plan, cached, _) = planned.into_parts();
            let mut staged =
                engine.stage_workspace_overlay_lexical_publication(plan, cached, &dirty).unwrap();
            let outcome = engine
                .apply_staged_workspace_overlay_lexical_publication(&mut staged, &mut || {
                    ControlFlow::Continue(())
                });
            assert!(matches!(outcome, ControlFlow::Continue(Ok(_))));
        }
        std::fs::set_permissions(&hidden_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();

        let owed =
            shared.lock().unwrap().as_ref().unwrap().workspace_overlay_retry_signals().unwrap();
        assert!(owed.needs_full_rescan, "withheld removals demand a clean rescan: {owed:?}");
        assert!(owed.unread_keys > 0, "the unreadable subtree left keys unread: {owed:?}");
        assert_eq!(owed.unembedded_entries, 0, "nothing readable is owed vectors: {owed:?}");
        let outcome = semantic_code_hits(
            &shared,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();
        assert!(matches!(outcome, CodeHits::Unavailable(SemanticUnavailable::OverlayPending)));
    }

    #[test]
    fn semantic_core_reports_pending_when_indexing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("workspace-search.db");
        let engine = crate::state::shared_engine(Some(SearchEngine::fts_only(&db_path).unwrap()));
        let outcome = semantic_code_hits(
            &engine,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Indexing)),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();

        assert!(matches!(outcome, CodeHits::Pending(_)));
    }

    #[test]
    fn semantic_core_degrades_to_lexical_when_query_embed_fails() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("workspace-search.db");
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(8),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            ..SearchConfig::default()
        };
        let engine =
            crate::state::shared_engine(Some(SearchEngine::new(&db_path, config).unwrap()));
        let outcome = semantic_code_hits(
            &engine,
            &tokio_util::sync::CancellationToken::new(),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            "обработка проведения документа",
            10,
        )
        .unwrap();

        assert!(matches!(outcome, CodeHits::Unavailable(SemanticUnavailable::EmbeddingFailed(_))));
    }

    /// The query embed runs off the engine lock, and a live root transition can land inside it.
    /// The hits are read after it, so the table that comes with them has to be the one they were
    /// read under, not the one from before the embed.
    #[test]
    fn hits_come_with_the_roots_they_were_read_under() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let (configuration, extension) = (workspace.join("cf"), workspace.join("ext"));
        std::fs::create_dir_all(&configuration).unwrap();
        std::fs::create_dir_all(&extension).unwrap();
        let (url, latch) =
            crate::state::test_support::spawn_latched_embedding_server(vec![1.0, 0.0, 0.0]);
        let config = crate::state::test_support::mock_semantic_config(&url);
        let mut engine = SearchEngine::new(&workspace.join("search.db"), config).unwrap();
        let build = |extensions: &[std::path::PathBuf]| {
            bsl_search::WorkspaceRoots::build(&workspace, &configuration, extensions).0
        };
        engine.set_workspace_roots(build(&[]));
        let shared = crate::state::shared_engine(Some(engine));

        let search = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                semantic_code_hits(
                    &shared,
                    &tokio_util::sync::CancellationToken::new(),
                    &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
                    WorkspaceSearchMode::SqliteLocal,
                    None,
                    None,
                    "обработка проведения документа",
                    10,
                )
                .unwrap()
            }
        });
        latch.wait_for_request();
        {
            let mut guard = shared.lock().unwrap();
            let engine = guard.as_mut().unwrap();
            engine.set_workspace_roots(build(&[extension]));
            assert!(engine.workspace_roots().unwrap().contains_id("ext"), "the root arrived");
        }
        latch.release();

        let CodeHits::Ready { roots, .. } = search.join().unwrap() else {
            panic!("the semantic search answers")
        };
        assert!(roots.expect("the engine has a table").contains_id("ext"));
    }

    #[test]
    fn foreign_local_profile_degrades_before_query_embedding_and_preserves_legacy_blobs() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("workspace-search.db");
        std::fs::write(
            workspace.join("CommonModule.bsl"),
            "Процедура ПроверитьИНН()\nКонецПроцедуры",
        )
        .unwrap();
        let chunk = Chunk {
            kind: ChunkKind::Procedure,
            name: "ПроверитьИНН".to_owned(),
            is_export: false,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "Процедура ПроверитьИНН()\nКонецПроцедуры".to_owned(),
        };
        let mut store = Store::open(&db_path).unwrap();
        store
            .reindex_file(
                "",
                "CommonModule.bsl",
                b"same-file",
                &[chunk],
                Some(&[vec![1.0, 0.0, 0.0]]),
            )
            .unwrap();
        drop(store);

        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute(
                "INSERT INTO meta (key, value) VALUES ('embedding_profile_identity', 'profile-v1:foreign')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO meta (key, value) VALUES ('embedding_profile_dimension', '3')",
                [],
            )
            .unwrap();
        drop(connection);
        let stored_blobs = || {
            let connection = Connection::open(&db_path).unwrap();
            let mut statement = connection
                .prepare("SELECT embedding FROM chunks WHERE embedding IS NOT NULL ORDER BY id")
                .unwrap();
            let blobs = statement
                .query_map([], |row| row.get::<_, Vec<u8>>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            blobs
        };
        let before = stored_blobs();
        assert_eq!(before.len(), 1);

        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "current-model".to_owned(),
                dim: Some(3),
                query_prefix: "current-query".to_owned(),
                document_prefix: "current-document".to_owned(),
                ..EmbedderConfig::default()
            },
            ..SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        assert!(!engine.embedding_profile_matches().unwrap());

        let result = super::super::hybrid::hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Ready)),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &bsl_search::IndexProgress::new(),
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();
        let body = result.structured_content.as_ref().expect("structured response");
        assert!(body["degraded"]
            .as_str()
            .unwrap()
            .contains("stored vectors do not match the current embedding profile"));
        assert_eq!(body["freshness"]["completeness"]["status"], "partial");
        assert!(body["freshness"]["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["code"] == "modality_degraded"));
        let hits = body["hits"].as_array().unwrap();
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit["modality"] == "L"));
        assert_eq!(stored_blobs(), before, "foreign-profile refusal must preserve BLOBs");

        // Old stores without a profile claim still follow the wire-alias compatibility rule.
        let legacy_path = workspace.join("legacy-search.db");
        let mut legacy_store = Store::open(&legacy_path).unwrap();
        legacy_store
            .reindex_file(
                "",
                "CommonModule.bsl",
                b"same-file",
                &[Chunk {
                    kind: ChunkKind::Procedure,
                    name: "ПроверитьИНН".to_owned(),
                    is_export: false,
                    annotations: Vec::new(),
                    line_start: 1,
                    line_end: 2,
                    text: "Процедура ПроверитьИНН()\nКонецПроцедуры".to_owned(),
                }],
                Some(&[vec![1.0, 0.0, 0.0]]),
            )
            .unwrap();
        drop(legacy_store);
        let legacy_config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "legacy-wire-alias".to_owned(),
                dim: Some(3),
                ..EmbedderConfig::default()
            },
            ..SearchConfig::default()
        };
        let legacy_engine = SearchEngine::new(&legacy_path, legacy_config).unwrap();
        assert!(legacy_engine.embedding_profile_matches().unwrap());
    }
}
