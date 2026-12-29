use super::acquire::{engine_lock_poisoned_error, try_acquire_engine};
use super::gating::{
    ensure_workspace_baseline_runtime_ready, ensure_workspace_search_allowed,
    external_baseline_mcp_error,
};
use super::types::{
    direct_search_initial_window, direct_search_max_window, AcquireFailure, CodeHits, DirectResult,
    SearchFailure, DIRECT_SEARCH_MAX_REFILL_ROUNDS,
};
use crate::baseline::{BaselineCall, ConfiguredBaselineStatus, ExternalBaselineService};
use crate::state::WorkspaceSearchMode;
use bsl_search::{
    merge_context_for_collection, merge_lexical, LexicalHit, SearchEngine, SearchHit,
};
use rmcp::ErrorData as McpError;
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// The shared baseline did not answer; it may the next time, whatever became of the local index.
pub(super) const BASELINE_UNAVAILABLE: &str =
    "Baseline lexical serving is temporarily unavailable; please retry shortly.";

#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "the lexical modality takes the tool-dispatch inputs plus the request's cancellation; a one-use context struct would only rename them"
)]
pub(super) fn lexical_code_hits(
    engine: &crate::state::SharedSearchEngine,
    cancel: &CancellationToken,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    query: &str,
    limit: usize,
) -> Result<CodeHits, SearchFailure> {
    lexical_code_hits_with_snapshot(
        engine,
        cancel,
        workspace_search_mode,
        configured_baseline,
        external_baseline,
        query,
        limit,
    )
    .map(|(hits, _)| hits)
}

#[allow(
    clippy::too_many_arguments,
    reason = "the lexical modality takes the tool-dispatch inputs plus the request's cancellation; a one-use context struct would only rename them"
)]
pub(super) fn lexical_code_hits_with_snapshot(
    engine: &crate::state::SharedSearchEngine,
    cancel: &CancellationToken,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    query: &str,
    limit: usize,
) -> Result<(CodeHits, Option<bsl_search::Snapshot>), SearchFailure> {
    let Ok(_disk_read) = engine.disk_gate.try_read() else {
        if engine.disk_gate.recovery_required() {
            return Err(McpError::internal_error(
                crate::diagnostics_state::DISK_RECOVERY_REQUIRED,
                Some(serde_json::json!({"recovery_required": true, "retry": false})),
            )
            .into());
        }
        return Ok((
            CodeHits::Pending(
                "Workspace filesystem transaction is in progress; retry shortly.".to_owned(),
            ),
            None,
        ));
    };
    ensure_workspace_search_allowed(configured_baseline)?;
    ensure_workspace_baseline_runtime_ready(
        workspace_search_mode.clone(),
        configured_baseline,
        external_baseline.as_ref(),
    )?;
    let mut resolved_baseline_snapshot = None;
    let guard = match try_acquire_engine(engine, cancel) {
        Ok(g) => g,
        Err(AcquireFailure::Poisoned) => return Err(engine_lock_poisoned_error().into()),
        Err(AcquireFailure::Cancelled) => return Err(SearchFailure::Cancelled),
        Err(AcquireFailure::TimedOut) => {
            if let Some(source) = external_baseline {
                match try_direct_lexical_code_no_overlay(
                    &source,
                    cancel,
                    query,
                    limit,
                    &mut resolved_baseline_snapshot,
                ) {
                    DirectResult::Found(hits) => {
                        if hits.is_empty() {
                            return Ok((
                                CodeHits::Pending(
                                    "No results found (overlay is warming up, only baseline search available)."
                                        .to_owned(),
                                ),
                                resolved_baseline_snapshot,
                            ));
                        }
                        // Engine lock is busy, so these are external-baseline direct hits
                        // with no reachable workspace root. Module-keyed methods still get a
                        // graph_id (root-independent); a path-fallback hit would be dropped,
                        // which is fine here — baseline paths are relative, not absolute.
                        return Ok((
                            CodeHits::Ready { hits, roots: None, overlay: None },
                            resolved_baseline_snapshot,
                        ));
                    }
                    DirectResult::Terminal(error) => {
                        return Err(external_baseline_mcp_error(&error).into());
                    }
                    DirectResult::Cancelled => return Err(SearchFailure::Cancelled),
                    DirectResult::Unavailable => {}
                }
            }
            return Ok((
                CodeHits::Pending(
                    "Search index is busy (a long operation is holding it); please try again in a moment."
                        .to_owned(),
                ),
                None,
            ));
        }
    };

    let mut hits = if let Some(source) = external_baseline {
        match guard.as_ref() {
            Some(engine) => {
                let direct_start = std::time::Instant::now();
                let direct = try_direct_lexical_code(
                    engine,
                    &source,
                    cancel,
                    query,
                    limit,
                    &mut resolved_baseline_snapshot,
                );
                tracing::debug!(
                    elapsed_ms = direct_start.elapsed().as_millis() as u64,
                    query_len = query.len(),
                    "search.code: try_direct_lexical_code"
                );
                match direct {
                    DirectResult::Found(hits) => hits,
                    DirectResult::Terminal(error) => {
                        return Err(external_baseline_mcp_error(&error).into());
                    }
                    DirectResult::Cancelled => return Err(SearchFailure::Cancelled),
                    // Direct baseline serving is unavailable (snapshot, overlay, or a transient
                    // serving-table absence). Do NOT fall back to `resolve_workspace_view`:
                    // that loads the whole baseline corpus under the engine lock and stalls
                    // search past the client timeout on a large remote overlay.
                    //
                    // In PostgresRemoteOverlay mode the local store has no baseline rows, so
                    // local `text_search` would silently return overlay-only or empty results
                    // while the real corpus is unreachable — a misleading "no matches found"
                    // instead of an honest transient state. Surface it as Pending so the caller
                    // retries.
                    //
                    // In SqliteLocal mode the local store IS the full corpus, so `text_search`
                    // is the correct bounded answer.
                    DirectResult::Unavailable => {
                        if matches!(
                            workspace_search_mode,
                            WorkspaceSearchMode::PostgresRemoteOverlay
                        ) {
                            return Ok((CodeHits::Pending(BASELINE_UNAVAILABLE.to_owned()), None));
                        }
                        let fallback_start = std::time::Instant::now();
                        let mut hits =
                            engine.text_search_read_only(query, limit, Some("code")).map_err(
                                |e| McpError::internal_error(format!("search error: {e}"), None),
                            )?;
                        prepend_local_dotted_definitions(engine, query, &mut hits, limit)?;
                        tracing::debug!(
                            elapsed_ms = fallback_start.elapsed().as_millis() as u64,
                            query_len = query.len(),
                            "search.code: lexical fallback text_search (baseline unavailable)"
                        );
                        hits
                    }
                }
            }
            None => match try_direct_lexical_code_no_overlay(
                &source,
                cancel,
                query,
                limit,
                &mut resolved_baseline_snapshot,
            ) {
                DirectResult::Found(hits) => hits,
                DirectResult::Terminal(error) => {
                    return Err(external_baseline_mcp_error(&error).into());
                }
                DirectResult::Cancelled => return Err(SearchFailure::Cancelled),
                DirectResult::Unavailable => return Ok((CodeHits::NoIndex, None)),
            },
        }
    } else {
        let Some(engine) = guard.as_ref() else {
            return Ok((CodeHits::NoIndex, None));
        };
        let mut hits = engine
            .text_search_read_only(query, limit, Some("code"))
            .map_err(|e| McpError::internal_error(format!("search error: {e}"), None))?;
        prepend_local_dotted_definitions(engine, query, &mut hits, limit)?;
        hits
    };
    hits.truncate(limit);

    let roots = guard.as_ref().and_then(|engine| engine.workspace_roots().cloned());
    let overlay = overlay_debt_for_answer(
        guard.as_ref().and_then(|engine| engine.workspace_overlay_debt().ok()),
    );
    Ok((CodeHits::Ready { hits, roots, overlay }, resolved_baseline_snapshot))
}

/// A lone dotted `Module.Method` (or `<Kind>.<Object>.<Method>`) code-search query whose own
/// definition chunk does not spell the module qualifier in its body text.
pub(super) struct DottedMethodQuery<'a> {
    kind: Option<bsl_metadata::MdoType>,
    object: &'a str,
    pub(super) method: &'a str,
}

impl<'a> DottedMethodQuery<'a> {
    pub(super) fn parse(query: &'a str) -> Option<Self> {
        let trimmed = query.trim();
        let trimmed = trimmed.strip_suffix("()").map(str::trim_end).unwrap_or(trimmed);
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        let is_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        let mut parts = trimmed.split('.');
        let p0 = parts.next()?;
        let p1 = parts.next()?;
        match (parts.next(), parts.next()) {
            (None, None) if is_ident(p0) && is_ident(p1) => {
                Some(Self { kind: None, object: p0, method: p1 })
            }
            (Some(p2), None) if is_ident(p0) && is_ident(p1) && is_ident(p2) => {
                let kind = bsl_metadata::MdoType::from_plural(p0).or_else(|| {
                    bsl_metadata::MdoType::all().iter().copied().find(|t| {
                        stdx::case::eq_ignore_case(t.russian_name(), p0)
                            || stdx::case::eq_ignore_case(t.english_name(), p0)
                    })
                })?;
                Some(Self { kind: Some(kind), object: p1, method: p2 })
            }
            _ => None,
        }
    }

    pub(super) fn matches_path(&self, path: &str) -> bool {
        let Some(scope) = ide::scope_for_path(path) else { return false };
        match self.kind {
            None | Some(bsl_metadata::MdoType::CommonModule) => scope
                .strip_prefix("common/")
                .is_some_and(|name| stdx::case::eq_ignore_case(name, self.object)),
            // `<Collection>.<Object>.<Method>()` in BSL always calls the manager module,
            // never an instance `object/` or `recordset/` module.
            Some(mdo_type) => {
                let Some(rest) = scope.strip_prefix("manager/") else {
                    return false;
                };
                let Some((en, name)) = rest.split_once('/') else { return false };
                en == mdo_type.english_name() && stdx::case::eq_ignore_case(name, self.object)
            }
        }
    }

    pub(super) fn matches_hit(&self, hit: &SearchHit) -> bool {
        super::render::is_method_kind(&hit.kind)
            && self.matches_path(&hit.file_path)
            && bsl_search::is_exact_symbol_definition(
                &hit.symbol_name,
                hit.source_span.as_ref(),
                self.method,
            )
    }
}

fn prepend_unique_definitions(hits: &mut Vec<SearchHit>, defs: Vec<SearchHit>, limit: usize) {
    if defs.is_empty() {
        return;
    }
    let key = |h: &SearchHit| {
        (h.root_id.clone(), h.file_path.clone(), h.symbol_name.clone(), h.line_start)
    };
    let mut seen: HashSet<_> = HashSet::new();
    let mut merged = Vec::with_capacity(hits.len() + defs.len());
    for hit in defs.into_iter().chain(std::mem::take(hits)) {
        if seen.insert(key(&hit)) {
            merged.push(hit);
        }
    }
    merged.truncate(limit);
    *hits = merged;
}

fn prepend_local_dotted_definitions(
    engine: &SearchEngine,
    query: &str,
    hits: &mut Vec<SearchHit>,
    limit: usize,
) -> Result<(), SearchFailure> {
    let Some(target) = DottedMethodQuery::parse(query) else {
        return Ok(());
    };
    let defs: Vec<SearchHit> = engine
        .find_code_symbol_definitions_read_only(target.method, |path| target.matches_path(path))
        .map_err(|e| McpError::internal_error(format!("search error: {e}"), None))?
        .into_iter()
        .filter(|h| super::render::is_method_kind(&h.kind))
        .collect();
    prepend_unique_definitions(hits, defs, limit);
    Ok(())
}

fn baseline_dotted_definitions_for_snapshot(
    source: &ExternalBaselineService,
    cancel: &CancellationToken,
    snapshot_id: &str,
    target: &DottedMethodQuery<'_>,
    hidden_paths: &HashSet<bsl_search::FileKey>,
    limit: usize,
) -> Result<Vec<SearchHit>, DirectResult> {
    match source.find_code_definitions(
        cancel,
        snapshot_id,
        target.method,
        target.object,
        limit.max(256),
    ) {
        Ok(hits) => Ok(hits
            .iter()
            .filter(|h| !hidden_paths.contains(&bsl_search::FileKey::new(&h.root_id, &h.path)))
            .map(SearchHit::from_lexical)
            .filter(|h| target.matches_hit(h))
            .collect()),
        Err(BaselineCall::Withdrawn) => Err(DirectResult::Cancelled),
        Err(BaselineCall::Failed(e)) => {
            if e.is_terminal() {
                warn!("direct lexical dotted lookup: terminal serving query error: {e}");
                Err(DirectResult::Terminal(e))
            } else {
                warn!("direct lexical dotted lookup: serving query failed: {e}");
                Err(DirectResult::Unavailable)
            }
        }
    }
}

/// What the answer may state about the overlay's debt, from what the engine reported.
///
/// An overlay that has never been built owes every change on disk and can count none of them:
/// its counts read the same zero a fully caught-up overlay reports. Only an initialized overlay
/// can vouch for its own debt, so anything else is unknown — never zero. Without this the answer
/// reads as complete for the whole life of a daemon whose overlay is never built at all, such as
/// a remote-overlay profile with no embedder.
fn overlay_debt_for_answer(
    reported: Option<bsl_search::WorkspaceOverlayDebt>,
) -> Option<(usize, usize)> {
    reported.filter(|owed| owed.initialized).map(|owed| (owed.pending, owed.unread))
}

/// The actor's snapshot answer as a direct-serving outcome; `Ok` carries the snapshot.
fn resolved_snapshot(
    resolution: Result<Option<(bsl_search::BaselineRef, bsl_search::Snapshot)>, BaselineCall>,
    what: &str,
) -> Result<bsl_search::Snapshot, DirectResult> {
    match resolution {
        Ok(Some((_, snapshot))) => Ok(snapshot),
        Ok(None) => Err(DirectResult::Unavailable),
        Err(BaselineCall::Withdrawn) => Err(DirectResult::Cancelled),
        Err(BaselineCall::Failed(e)) => {
            if e.is_terminal() {
                warn!("{what}: terminal snapshot resolution error: {e}");
                return Err(DirectResult::Terminal(e));
            }
            warn!("{what}: snapshot resolution failed: {e}");
            Err(DirectResult::Unavailable)
        }
    }
}

fn try_direct_lexical_code_no_overlay(
    source: &ExternalBaselineService,
    cancel: &CancellationToken,
    query: &str,
    limit: usize,
    resolved_out: &mut Option<bsl_search::Snapshot>,
) -> DirectResult {
    let snapshot =
        match resolved_snapshot(source.resolve_snapshot(cancel), "direct lexical (no overlay)") {
            Ok(snapshot) => snapshot,
            Err(outcome) => return outcome,
        };
    *resolved_out = Some(snapshot.clone());
    let mut hits =
        match source.lexical_search(cancel, snapshot.id.0.as_str(), query, Some("code"), limit) {
            Ok(hits) => hits.iter().map(SearchHit::from_lexical).collect(),
            Err(BaselineCall::Withdrawn) => return DirectResult::Cancelled,
            Err(BaselineCall::Failed(e)) => {
                if e.is_terminal() {
                    warn!("direct lexical (no overlay): terminal serving query error: {e}");
                    return DirectResult::Terminal(e);
                }
                warn!("direct lexical (no overlay): serving query failed: {e}");
                return DirectResult::Unavailable;
            }
        };
    if let Some(target) = DottedMethodQuery::parse(query) {
        let empty_hidden = HashSet::new();
        let defs = match baseline_dotted_definitions_for_snapshot(
            source,
            cancel,
            snapshot.id.0.as_str(),
            &target,
            &empty_hidden,
            limit,
        ) {
            Ok(defs) => defs,
            Err(outcome) => return outcome,
        };
        prepend_unique_definitions(&mut hits, defs, limit);
    }
    DirectResult::Found(hits)
}

fn try_direct_lexical_code(
    engine: &SearchEngine,
    source: &ExternalBaselineService,
    cancel: &CancellationToken,
    query: &str,
    limit: usize,
    resolved_out: &mut Option<bsl_search::Snapshot>,
) -> DirectResult {
    let snapshot = match resolved_snapshot(source.resolve_snapshot(cancel), "direct lexical") {
        Ok(snapshot) => snapshot,
        Err(outcome) => return outcome,
    };
    *resolved_out = Some(snapshot.clone());
    let (overlay_hits, hidden_paths) =
        match engine.workspace_overlay_lexical_hits_read_only(query, limit) {
            Ok(r) => r,
            Err(e) => {
                warn!("direct lexical: overlay query failed: {e}");
                return DirectResult::Unavailable;
            }
        };
    let overlay_lexical: Vec<LexicalHit> = overlay_hits.iter().map(SearchHit::to_lexical).collect();
    let mut hits = match merge_direct_lexical_with_refill(
        &overlay_lexical,
        &hidden_paths,
        cancel,
        limit,
        |fetch_limit| {
            source.lexical_search(cancel, snapshot.id.0.as_str(), query, Some("code"), fetch_limit)
        },
    ) {
        DirectResult::Found(hits) => hits,
        other => return other,
    };
    if let Some(target) = DottedMethodQuery::parse(query) {
        let (mut defs, def_hidden) = match engine
            .workspace_overlay_symbol_definitions_read_only(target.method, |p| {
                target.matches_path(p)
            }) {
            Ok(res) => res,
            Err(e) => {
                warn!("direct lexical: overlay dotted lookup failed: {e}");
                return DirectResult::Unavailable;
            }
        };
        defs.retain(|h| super::render::is_method_kind(&h.kind));
        let mut all_hidden = hidden_paths;
        all_hidden.extend(def_hidden);
        let baseline_defs = match baseline_dotted_definitions_for_snapshot(
            source,
            cancel,
            snapshot.id.0.as_str(),
            &target,
            &all_hidden,
            limit,
        ) {
            Ok(defs) => defs,
            Err(outcome) => return outcome,
        };
        defs.extend(baseline_defs);
        prepend_unique_definitions(&mut hits, defs, limit);
    }
    DirectResult::Found(hits)
}

fn merge_direct_lexical_with_refill<F>(
    overlay_hits: &[LexicalHit],
    hidden_paths: &HashSet<bsl_search::FileKey>,
    cancel: &CancellationToken,
    limit: usize,
    mut fetch_baseline: F,
) -> DirectResult
where
    F: FnMut(usize) -> Result<Vec<LexicalHit>, BaselineCall>,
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
                    warn!("direct lexical: terminal serving query error: {e}");
                    return DirectResult::Terminal(e);
                }
                warn!("direct lexical: serving query failed: {e}");
                return DirectResult::Unavailable;
            }
        };

        best = merge_lexical(&baseline_hits, overlay_hits, &context, limit)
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
    use super::super::test_support::lexical_hit;
    use super::super::types::DirectResult;
    use super::merge_direct_lexical_with_refill;
    use super::overlay_debt_for_answer;
    use bsl_search::{
        lexical_hits_for_resolved_view, BaselineRef, CorpusId, IndexedDocument, ResolvedView,
    };
    use std::collections::HashSet;

    /// Four overlays, one question each: can this answer state what the overlay still owes?
    /// Only an initialized one can. The two uninitialized cases are the same answer for
    /// opposite-looking counts — a marked overlay and one that has never had a mark in its
    /// life, which is what a profile with no embedder looks like for ever.
    #[test]
    fn only_an_initialized_overlay_can_vouch_for_its_own_debt() {
        use bsl_search::WorkspaceOverlayDebt;

        let owed = |initialized, pending, unread| {
            Some(WorkspaceOverlayDebt { initialized, pending, unread })
        };

        assert_eq!(
            overlay_debt_for_answer(owed(false, 0, 0)),
            None,
            "an overlay that was never built owes an unknown amount, not nothing"
        );
        assert_eq!(
            overlay_debt_for_answer(owed(false, 3, 1)),
            None,
            "its counts do not become trustworthy because they are nonzero"
        );
        assert_eq!(
            overlay_debt_for_answer(owed(true, 0, 0)),
            Some((0, 0)),
            "an initialized overlay with nothing owed is a complete answer"
        );
        assert_eq!(
            overlay_debt_for_answer(owed(true, 2, 1)),
            Some((2, 1)),
            "an initialized overlay states the count it owes"
        );
        assert_eq!(
            overlay_debt_for_answer(None),
            None,
            "an engine that could not be read owes an unknown amount"
        );
    }

    #[test]
    fn direct_lexical_refill_recovers_results_hidden_by_overlay() {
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
            lexical_hit("src/hidden1.bsl", "Hidden1", 100.0),
            lexical_hit("src/hidden2.bsl", "Hidden2", 99.0),
            lexical_hit("src/hidden3.bsl", "Hidden3", 98.0),
            lexical_hit("src/hidden4.bsl", "Hidden4", 97.0),
            lexical_hit("src/hidden5.bsl", "Hidden5", 96.0),
            lexical_hit("src/hidden6.bsl", "Hidden6", 95.0),
            lexical_hit("src/hidden7.bsl", "Hidden7", 94.0),
            lexical_hit("src/hidden8.bsl", "Hidden8", 93.0),
            lexical_hit("src/hidden9.bsl", "Hidden9", 92.0),
            lexical_hit("src/visible1.bsl", "Visible1", 91.0),
            lexical_hit("src/visible2.bsl", "Visible2", 90.0),
            lexical_hit("src/visible3.bsl", "Visible3", 89.0),
        ];
        let mut requested_limits = Vec::new();

        let result = merge_direct_lexical_with_refill(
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
            panic!("expected lexical refill to produce hits");
        };
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits.iter().map(|hit| hit.file_path.as_str()).collect::<Vec<_>>(),
            vec!["src/visible1.bsl", "src/visible2.bsl", "src/visible3.bsl"]
        );
        assert_eq!(requested_limits, vec![9, 18]);
    }

    #[test]
    fn resolved_view_lexical_search_returns_exact_match_first() {
        let view = ResolvedView::new(
            BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "snapshot-1"),
            vec![
                IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: bsl_search::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "A.bsl".to_owned(),
                    symbol_name: "НайтиПроцедуру".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 1,
                    line_end: 2,
                    text: "body".to_owned(),
                    content_hash: "a".to_owned(),
                    graph_context: None,
                    source_span: None,
                },
                IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: bsl_search::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "B.bsl".to_owned(),
                    symbol_name: "Другая".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 1,
                    line_end: 2,
                    text: "внутри НайтиПроцедуру".to_owned(),
                    content_hash: "b".to_owned(),
                    graph_context: None,
                    source_span: None,
                },
            ],
        );

        let hits = lexical_hits_for_resolved_view(&view, "НайтиПроцедуру", 10, Some("code"));

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].file_path, "A.bsl");
        assert!(hits[0].score > hits[1].score);
    }
}

#[cfg(test)]
mod postgres_lexical_first_tests {
    use super::super::types::CodeHits;
    use super::lexical_code_hits;
    use crate::baseline::{BaselineRequestKind, ExternalBaselineService};
    use crate::state::test_support::{env_lock, EnvVarGuard};
    use crate::state::{SharedState, WorkspaceSearchMode};
    use bsl_search::{
        BaselineManifestFile, BaselineRef, CorpusId, Snapshot, WorkspaceBaselineManifest,
        CONFIGURATION_ROOT_ID,
    };
    use std::fs;
    use tokio_util::sync::CancellationToken;

    pub(super) fn workspace_cache(
        workspace: &std::path::Path,
    ) -> crate::cache::WorkspaceCacheLayout {
        let project = crate::project::at(workspace).expect("the fixture project parses");
        let scope = crate::cache::expected_scope_from_env().expect("the fixture scope is valid");
        crate::cache::WorkspaceCacheLayout::for_project_in_current_dir(
            &project,
            None,
            scope.as_deref(),
        )
        .expect("the fixture cache namespace resolves")
    }

    /// The rendered `search_code` lines for one query: what a caller actually sees.
    fn served_lines(
        shared: &crate::state::SharedSearchEngine,
        service: &std::sync::Arc<ExternalBaselineService>,
        query: &str,
    ) -> Vec<String> {
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };
        let outcome = lexical_code_hits(
            shared,
            &CancellationToken::new(),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            Some(std::sync::Arc::clone(service)),
            query,
            20,
        )
        .expect("the lexical dispatch answers");
        let CodeHits::Ready { hits, .. } = outcome else {
            panic!("the lexical dispatch must answer");
        };
        hits.iter().map(|hit| format!("{} {}", hit.symbol_name, hit.text)).collect()
    }

    /// Publish one incremental batch the way the overlay backlog does: mark, capture, prepare
    /// against a reader, then commit under the engine lock.
    fn publish_point_batch(
        shared: &crate::state::SharedSearchEngine,
        paths: &[std::path::PathBuf],
    ) {
        let mut batch = {
            let guard = shared.lock().unwrap();
            let engine = guard.as_ref().expect("the engine is published");
            for path in paths {
                assert!(
                    engine.mark_workspace_path_dirty(path).unwrap(),
                    "the drift mark landed for {}",
                    path.display()
                );
            }
            let capture = engine
                .capture_point_refresh(bsl_search::POINT_BATCH_KEYS)
                .unwrap()
                .expect("the backlog holds the marked keys");
            let reader = bsl_search::Store::open_reader(capture.db_path()).unwrap();
            capture.prepare(&reader, &|| false).unwrap()
        };
        let guard = shared.lock().unwrap();
        let published = guard.as_ref().unwrap().publish_point_refresh(&mut batch).unwrap();
        assert!(
            matches!(published, bsl_search::PointPublish::Applied { .. }),
            "the incremental batch settled: {published:?}"
        );
    }

    /// A baseline actor with a manifest naming `Changed.bsl` and `Deleted.bsl`, and a lexical
    /// search that always answers with the OLD changed text, the DELETED text and an unchanged
    /// module. Without the local overlay those stale rows are exactly what a caller would see.
    pub(super) fn stale_baseline() -> std::sync::Arc<ExternalBaselineService> {
        ExternalBaselineService::with_worker_for_test(move |kind| {
            match kind {
                BaselineRequestKind::ResolveSnapshot { reply } => {
                    let _ = reply.send(Ok(Some((
                        BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "snap-1"),
                        Snapshot::new("snap-1", CorpusId::WorkspaceCode),
                    ))));
                }
                BaselineRequestKind::LoadBaselineManifest { reply, .. } => {
                    let manifest_file = |path: &str, object: &str| BaselineManifestFile {
                        collection: "code".to_owned(),
                        root_id: CONFIGURATION_ROOT_ID.to_owned(),
                        path: path.to_owned(),
                        file_fingerprint: format!("old-{path}"),
                        document_count: 1,
                        file_object_id: object.to_owned(),
                    };
                    let _ = reply.send(Ok(WorkspaceBaselineManifest {
                        snapshot_id: "snap-1".to_owned(),
                        snapshot_fingerprint: None,
                        files: vec![
                            manifest_file("Changed.bsl", "object-changed"),
                            manifest_file("Deleted.bsl", "object-deleted"),
                        ],
                    }));
                }
                BaselineRequestKind::LexicalSearch { reply, .. } => {
                    let hit = |path: &str, symbol: &str, rank: f32| bsl_search::LexicalHit {
                        source_span: None,
                        collection: "code".to_owned(),
                        root_id: CONFIGURATION_ROOT_ID.to_owned(),
                        path: path.to_owned(),
                        symbol_name: symbol.to_owned(),
                        kind: "procedure".to_owned(),
                        line_start: 1,
                        line_end: 10,
                        text: format!("Процедура {symbol}()\nКонецПроцедуры"),
                        rank,
                    };
                    let _ = reply.send(Ok(vec![
                        hit("Changed.bsl", "СтараяВерсия", 90.0),
                        hit("Deleted.bsl", "Удалённая", 89.0),
                        hit("Unchanged.bsl", "Неизменная", 88.0),
                    ]));
                }
                BaselineRequestKind::FindCodeDefinitions { reply, .. } => {
                    let _ = reply.send(Ok(vec![]));
                }
                BaselineRequestKind::SemanticSearch { reply, .. } => {
                    let _ = reply.send(Ok(vec![]));
                }
                BaselineRequestKind::LoadReferenceSnapshotDocuments { reply, .. } => {
                    let _ = reply.send(Ok(None));
                }
                BaselineRequestKind::EmbeddingIdentity { reply } => {
                    let _ = reply.send(Ok(None));
                }
                BaselineRequestKind::Shutdown { reply } => {
                    let _ = reply.send(());
                    return std::ops::ControlFlow::Break(());
                }
            }
            std::ops::ControlFlow::Continue(())
        })
    }

    /// With a shared baseline an empty engine slot is not the end of the search: the baseline
    /// serves without it, and a refusal of the local index only explains what is missing.
    #[test]
    fn a_refused_local_index_leaves_the_baseline_serving() {
        use crate::tools::search::hybrid::hybrid_code_cancellable;
        use crate::tools::search::types::MissingIndex;
        use crate::tools::search::WorkspaceFacts;

        let silent = ExternalBaselineService::with_worker_for_test(|kind| {
            if let BaselineRequestKind::ResolveSnapshot { reply } = kind {
                let _ = reply.send(Ok(None));
            }
            std::ops::ControlFlow::Continue(())
        });
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };
        let ask = |service: &std::sync::Arc<ExternalBaselineService>, refused: bool| {
            hybrid_code_cancellable(
                &crate::state::shared_engine(None),
                &CancellationToken::new(),
                &std::sync::Arc::new(std::sync::Mutex::new(
                    crate::state::SemanticRuntimeStatus::Failed("boot".to_owned()),
                )),
                None,
                WorkspaceSearchMode::PostgresRemoteOverlay,
                Some(&configured),
                Some(std::sync::Arc::clone(service)),
                &bsl_search::IndexProgress::new(),
                "Процедура",
                10,
                usize::MAX,
                WorkspaceFacts::default(),
                refused.then(|| MissingIndex::Refused {
                    reason_code: "native_failure",
                    message: "the local index is refused".to_owned(),
                }),
            )
            .expect("a baseline that may answer the next time is worth a retry")
            .structured_content
            .unwrap()
        };

        let building = ask(&silent, false);
        assert_eq!(building["detail"], crate::tools::search::types::INDEX_BUILDING);
        let refused = ask(&silent, true);
        assert_eq!(refused["detail"], super::BASELINE_UNAVAILABLE);
        assert!(refused["retry_after_ms"].is_u64(), "{refused}");

        let served = ask(&stale_baseline(), true);
        assert!(served["total"].as_u64().unwrap() > 0, "{served}");
        assert_eq!(served["degraded"], "the local index is refused", "not a build in progress");
    }

    /// The card's acceptance fixture, through the production init and the real lexical dispatch:
    /// with no embedder at all, an added, a changed and a deleted local `.bsl` are visible in
    /// `search_code` after the startup Phase A, the stale baseline rows are hidden, and an
    /// unchanged baseline module still comes through from PostgreSQL.
    #[test]
    fn postgres_boot_without_an_embedder_serves_local_edits_lexically() {
        let _lock = env_lock();
        let _embedding_url = EnvVarGuard::unset("EMBEDDING_URL");
        let _embedding_model = EnvVarGuard::unset("EMBEDDING_MODEL");
        let _embedding_dim = EnvVarGuard::unset("EMBEDDING_DIM");

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(
            workspace.join("Configuration.xml"),
            "<Configuration><Name>Конфа</Name></Configuration>",
        )
        .unwrap();
        fs::write(workspace.join("Changed.bsl"), "Процедура НоваяВерсия()\nКонецПроцедуры")
            .unwrap();
        fs::write(workspace.join("New.bsl"), "Процедура Добавлена()\nКонецПроцедуры").unwrap();
        fs::write(workspace.join("Unchanged.bsl"), "Процедура Неизменная()\nКонецПроцедуры")
            .unwrap();
        let cache = workspace_cache(workspace);
        cache.ensure().unwrap();

        let service = stale_baseline();
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(service.clone()),
        )
        .expect("the PostgreSQL overlay boot publishes an engine without an embedder");
        assert!(
            matches!(startup_overlay, Some(crate::state::OverlayWarmupState::LexicalOnly)),
            "no embedder means a lexical-only startup outcome, got {startup_overlay:?}"
        );
        let shared = crate::state::shared_engine(Some(engine));
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };

        let outcome = lexical_code_hits(
            &shared,
            &CancellationToken::new(),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            Some(service),
            "Процедура",
            20,
        )
        .unwrap();
        let CodeHits::Ready { hits, .. } = outcome else {
            panic!("the lexical dispatch must answer");
        };
        let served: Vec<String> =
            hits.iter().map(|hit| format!("{} {}", hit.symbol_name, hit.text)).collect();
        let has = |needle: &str| served.iter().any(|text| text.contains(needle));
        assert!(has("НоваяВерсия"), "the edited text is served: {served:?}");
        assert!(has("Добавлена"), "the added file is served: {served:?}");
        assert!(!has("СтараяВерсия"), "the baseline copy of the edit is hidden: {served:?}");
        assert!(!has("Удалённая"), "the deleted baseline file is hidden: {served:?}");
        assert!(has("Неизменная"), "an untouched baseline module still comes through: {served:?}");
    }

    /// The same fixture with a configured embedder whose endpoint refuses connections: the
    /// startup Phase A still publishes the lexical overlay, so the local edits are served while
    /// the semantic half is owed, and the failure is not allowed to hide them.
    #[test]
    fn postgres_boot_with_a_failing_embedder_still_serves_local_edits() {
        let _lock = env_lock();
        let _enabled = EnvVarGuard::set("BSL_TEST_EMBEDDING", "1");
        let _embedding_url = EnvVarGuard::set("EMBEDDING_URL", "http://127.0.0.1:1");
        let _embedding_model = EnvVarGuard::set("EMBEDDING_MODEL", "test-model");
        let _embedding_dim = EnvVarGuard::set("EMBEDDING_DIM", "3");

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(
            workspace.join("Configuration.xml"),
            "<Configuration><Name>Конфа</Name></Configuration>",
        )
        .unwrap();
        fs::write(workspace.join("Changed.bsl"), "Процедура НоваяВерсия()\nКонецПроцедуры")
            .unwrap();
        fs::write(workspace.join("New.bsl"), "Процедура Добавлена()\nКонецПроцедуры").unwrap();
        fs::write(workspace.join("Unchanged.bsl"), "Процедура Неизменная()\nКонецПроцедуры")
            .unwrap();
        workspace_cache(workspace).ensure().unwrap();

        let service = stale_baseline();
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(service.clone()),
        )
        .expect("the PostgreSQL overlay boot publishes an engine over a failing embedder");
        assert!(
            matches!(startup_overlay, Some(crate::state::OverlayWarmupState::Pending)),
            "a clean overlay with owed vectors is pending, got {startup_overlay:?}"
        );
        let shared = crate::state::shared_engine(Some(engine));
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };

        let outcome = lexical_code_hits(
            &shared,
            &CancellationToken::new(),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            Some(service),
            "Процедура",
            20,
        )
        .unwrap();
        let CodeHits::Ready { hits, .. } = outcome else {
            panic!("the lexical dispatch must answer");
        };
        let served: Vec<String> =
            hits.iter().map(|hit| format!("{} {}", hit.symbol_name, hit.text)).collect();
        let has = |needle: &str| served.iter().any(|text| text.contains(needle));
        assert!(has("НоваяВерсия") && has("Добавлена"), "{served:?}");
        assert!(!has("СтараяВерсия") && !has("Удалённая"), "{served:?}");
        assert!(has("Неизменная"), "{served:?}");
    }

    /// The card's third embedder mode through the production boot and the real hybrid dispatch:
    /// the endpoint HOLDS the first Phase-B batch, yet `search_code` answers with the local
    /// lexical merge, the stale baseline rows hidden, and the honest degradation note — and no
    /// query embedding is paid for the wait. Releasing the batch finishes the semantic half.
    #[test]
    fn postgres_boot_with_a_held_embedder_answers_before_phase_b_finishes() {
        use crate::state::test_support::spawn_latched_embedding_server;
        use crate::state::{OverlayWarmupState, SemanticRuntimeStatus, WorkspaceSearchApply};
        use crate::tools::search::hybrid::hybrid_code_cancellable;
        use crate::tools::search::render::WorkspaceFacts;
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        let _lock = env_lock();
        let (url, latch) = spawn_latched_embedding_server(vec![1.0, 0.0, 0.0]);
        let _enabled = EnvVarGuard::set("BSL_TEST_EMBEDDING", "1");
        let _embedding_url = EnvVarGuard::set("EMBEDDING_URL", &url);
        let _embedding_model = EnvVarGuard::set("EMBEDDING_MODEL", "test-model");
        let _embedding_dim = EnvVarGuard::set("EMBEDDING_DIM", "3");

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(
            workspace.join("Configuration.xml"),
            "<Configuration><Name>Конфа</Name></Configuration>",
        )
        .unwrap();
        fs::write(workspace.join("Changed.bsl"), "Процедура НоваяВерсия()\nКонецПроцедуры")
            .unwrap();
        fs::write(workspace.join("New.bsl"), "Процедура Добавлена()\nКонецПроцедуры").unwrap();
        fs::write(workspace.join("Unchanged.bsl"), "Процедура Неизменная()\nКонецПроцедуры")
            .unwrap();
        workspace_cache(workspace).ensure().unwrap();

        let service = stale_baseline();
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(service.clone()),
        )
        .expect("the boot publishes the lexical overlay while the embedder is unanswered");
        assert!(
            matches!(startup_overlay, Some(OverlayWarmupState::Pending)),
            "a clean overlay with owed vectors is pending, got {startup_overlay:?}"
        );
        let shared = crate::state::shared_engine(Some(engine));
        let warmup = Arc::new(Mutex::new(OverlayWarmupState::Pending));
        // What the retry driver writes before it starts a pass over a semantic engine.
        let runtime = Arc::new(Mutex::new(SemanticRuntimeStatus::OverlaySyncing));

        let pass_engine = Arc::clone(&shared);
        let pass_warmup = Arc::clone(&warmup);
        let pass = std::thread::spawn(move || {
            SharedState::run_overlay_warmup_for_test(&pass_engine, &pass_warmup)
        });
        latch.wait_for_request();
        let requests_before_query = latch.request_count();

        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };
        let (answer_tx, answer_rx) = mpsc::channel();
        let query_engine = Arc::clone(&shared);
        let query_runtime = Arc::clone(&runtime);
        let query_service = Some(service);
        std::thread::spawn(move || {
            let answer = hybrid_code_cancellable(
                &query_engine,
                &CancellationToken::new(),
                &query_runtime,
                None,
                WorkspaceSearchMode::PostgresRemoteOverlay,
                Some(&configured),
                query_service,
                &bsl_search::IndexProgress::new(),
                "Процедура",
                20,
                usize::MAX,
                WorkspaceFacts::default(),
                None,
            );
            let _ = answer_tx.send(answer);
        });
        let answer = match answer_rx
            .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(30)))
        {
            Ok(answer) => answer,
            Err(_) => {
                // Free the pass before failing, so the failure is the assertion and not a
                // fixture thread stuck on a temporary directory.
                latch.release();
                panic!("the query waited for Phase B instead of answering lexically");
            }
        };
        let answer = answer.expect("the hybrid dispatch answers");
        let text = &answer.content[0].as_text().expect("text content").text;
        assert!(text.contains("НоваяВерсия"), "the local edit is served: {text}");
        assert!(text.contains("Добавлена"), "the added file is served: {text}");
        assert!(!text.contains("СтараяВерсия"), "the baseline copy is hidden: {text}");
        assert!(!text.contains("Удалённая"), "the deleted baseline file is hidden: {text}");
        assert!(text.contains("Неизменная"), "the untouched baseline hit survives: {text}");
        assert!(
            text.contains("-- semantic skipped: workspace overlay warmup is pending --"),
            "the answer states the semantic half is owed: {text}"
        );
        assert_eq!(
            latch.request_count(),
            requests_before_query,
            "the query paid no embedding round-trip while Phase B was in flight"
        );

        latch.release();
        let outcome = pass.join().expect("the overlay pass thread joins");
        assert!(
            matches!(outcome, WorkspaceSearchApply::Applied(OverlayWarmupState::Synced { .. })),
            "the released pass attaches every vector: {outcome:?}"
        );
        assert!(matches!(*warmup.lock().unwrap(), OverlayWarmupState::Synced { .. }));
        let embedded = latch.recorded_inputs();
        assert!(
            embedded.iter().any(|input| input.contains("НоваяВерсия")),
            "Phase B embedded the local document: {embedded:?}"
        );
        assert!(
            !embedded.iter().any(|input| input.trim() == "Процедура"),
            "no query text was ever embedded: {embedded:?}"
        );
    }

    /// I3: after a lexical-only boot the incremental path serves add/change/delete without any
    /// Phase B at all, and a deleted baseline file does not come back through PostgreSQL.
    #[test]
    fn incremental_edits_after_a_lexical_only_boot_are_served() {
        let _lock = env_lock();
        let _embedding_url = EnvVarGuard::unset("EMBEDDING_URL");
        let _embedding_model = EnvVarGuard::unset("EMBEDDING_MODEL");
        let _embedding_dim = EnvVarGuard::unset("EMBEDDING_DIM");

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(
            workspace.join("Configuration.xml"),
            "<Configuration><Name>Конфа</Name></Configuration>",
        )
        .unwrap();
        fs::write(workspace.join("Changed.bsl"), "Процедура НоваяВерсия()\nКонецПроцедуры")
            .unwrap();
        fs::write(workspace.join("Unchanged.bsl"), "Процедура Неизменная()\nКонецПроцедуры")
            .unwrap();
        workspace_cache(workspace).ensure().unwrap();

        let service = stale_baseline();
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(service.clone()),
        )
        .expect("the PostgreSQL overlay boot publishes an engine without an embedder");
        assert!(
            matches!(startup_overlay, Some(crate::state::OverlayWarmupState::LexicalOnly)),
            "no embedder means a lexical-only startup outcome, got {startup_overlay:?}"
        );
        let shared = crate::state::shared_engine(Some(engine));

        // An edit and an addition land after Phase A: the point path publishes them, and no
        // semantic half exists to publish anything at all.
        fs::write(workspace.join("Changed.bsl"), "Процедура ВтораяРедакция()\nКонецПроцедуры")
            .unwrap();
        fs::write(workspace.join("Added.bsl"), "Процедура ДобавленаПозже()\nКонецПроцедуры")
            .unwrap();
        publish_point_batch(&shared, &[workspace.join("Changed.bsl"), workspace.join("Added.bsl")]);
        let served = served_lines(&shared, &service, "Процедура");
        let has = |needle: &str| served.iter().any(|text| text.contains(needle));
        assert!(has("ВтораяРедакция"), "the edit is served: {served:?}");
        assert!(has("ДобавленаПозже"), "the addition is served: {served:?}");
        assert!(!has("НоваяВерсия"), "the superseded local version is gone: {served:?}");
        assert!(!has("СтараяВерсия"), "the baseline copy stays hidden: {served:?}");

        // Removing the locally edited file must not resurrect its baseline row.
        fs::remove_file(workspace.join("Changed.bsl")).unwrap();
        publish_point_batch(&shared, &[workspace.join("Changed.bsl")]);
        let served = served_lines(&shared, &service, "Процедура");
        let has = |needle: &str| served.iter().any(|text| text.contains(needle));
        assert!(!has("ВтораяРедакция"), "the deleted local file is gone: {served:?}");
        assert!(!has("СтараяВерсия"), "a deleted baseline file does not come back: {served:?}");
        assert!(has("Неизменная"), "untouched baseline rows still serve: {served:?}");
    }
}

#[cfg(test)]
mod warm_boot_tests {
    use super::super::types::CodeHits;
    use super::lexical_code_hits;
    use super::postgres_lexical_first_tests::{stale_baseline, workspace_cache};
    use crate::state::test_support::{env_lock, spawn_recording_embedding_server, EnvVarGuard};
    use crate::state::{
        OverlayWarmupState, SharedState, WorkspaceSearchApply, WorkspaceSearchMode,
    };
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    /// I5: a full warm vector cache reaches `Synced` in the startup Phase A itself — no retry pass
    /// is due and no input is paid for twice — and the dispatch still serves the local edit. The
    /// control is the first boot, which had to run Phase B for the same document.
    #[test]
    fn a_warm_vector_cache_reaches_a_finished_verdict_at_publication() {
        let _lock = env_lock();
        let (url, requests) = spawn_recording_embedding_server();
        let _enabled = EnvVarGuard::set("BSL_TEST_EMBEDDING", "1");
        let _embedding_url = EnvVarGuard::set("EMBEDDING_URL", &url);
        let _embedding_model = EnvVarGuard::set("EMBEDDING_MODEL", "test-model");
        let _embedding_dim = EnvVarGuard::set("EMBEDDING_DIM", "3");

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(
            workspace.join("Configuration.xml"),
            "<Configuration><Name>Конфа</Name></Configuration>",
        )
        .unwrap();
        std::fs::write(workspace.join("Changed.bsl"), "Процедура НоваяВерсия()\nКонецПроцедуры")
            .unwrap();
        workspace_cache(workspace).ensure().unwrap();

        // First boot: the vectors are still owed, so the startup verdict is Pending and the pass
        // pays for them.
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(stale_baseline()),
        )
        .expect("the PostgreSQL overlay boot publishes an engine");
        assert!(
            matches!(startup_overlay, Some(OverlayWarmupState::Pending)),
            "the cold vector cache leaves the pass owing vectors, got {startup_overlay:?}"
        );
        let shared = crate::state::shared_engine(Some(engine));
        let warmup = Arc::new(Mutex::new(OverlayWarmupState::Pending));
        let paid = SharedState::run_overlay_warmup_for_test(&shared, &warmup);
        assert!(
            matches!(paid, WorkspaceSearchApply::Applied(OverlayWarmupState::Synced { .. })),
            "the first pass embeds the local document: {paid:?}"
        );
        let paid_requests = requests.lock().unwrap().inputs.len();
        assert_eq!(paid_requests, 1, "one document was paid for on the cold boot");
        // Drop the engine so the second boot reopens the same cache and SQLite database.
        shared.lock().unwrap().take();

        // Second boot: the same publication reaches its final verdict without a pass and without
        // paying for the same input again.
        let (engine, startup_overlay) = SharedState::init_workspace_search_engine_for_test(
            workspace,
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(stale_baseline()),
        )
        .expect("the warm PostgreSQL overlay boot publishes an engine");
        assert!(
            matches!(startup_overlay, Some(OverlayWarmupState::Synced { overlay_files: 1, .. })),
            "a warm cache is Synced at publication, got {startup_overlay:?}"
        );
        let signals = engine.workspace_overlay_retry_signals().unwrap();
        assert!(signals.initialized);
        assert_eq!(signals.unembedded_entries, 0, "the warm vectors are attached");
        assert_eq!(
            requests.lock().unwrap().inputs.len(),
            paid_requests,
            "the warm cache paid for nothing twice"
        );
        let shared = crate::state::shared_engine(Some(engine));
        assert!(
            !crate::state::overlay_retry::OverlayRetry::unstarted_for_test(Arc::clone(&shared))
                .should_run_for_test(),
            "a finished warm verdict needs no retry pass"
        );
        let configured = crate::baseline::ConfiguredBaselineStatus {
            backend: "sqlite",
            selection: "workspace".to_owned(),
            issue: None,
            support: None,
        };
        let outcome = lexical_code_hits(
            &shared,
            &CancellationToken::new(),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            Some(stale_baseline()),
            "Процедура",
            20,
        )
        .unwrap();
        let CodeHits::Ready { hits, .. } = outcome else {
            panic!("the lexical dispatch must answer");
        };
        let served: Vec<String> =
            hits.iter().map(|hit| format!("{} {}", hit.symbol_name, hit.text)).collect();
        assert!(
            served.iter().any(|text| text.contains("НоваяВерсия")),
            "the warm boot serves the local edit: {served:?}"
        );
    }
}
