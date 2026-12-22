//! Search a saved session generation and project qualified shared rows onto its roots.
use super::gating::ensure_workspace_search_allowed;
use super::render::{format_code_hits, hits_response, Envelope};
use super::types::{direct_search_max_window, SearchFailure};
use super::wait::embed_unless_cancelled;
use crate::baseline::{BaselineCall, ExternalBaselineService};
use crate::state::{SemanticRuntimeStatus, SharedState, WorkspaceSearchMode};
use crate::worktree::SessionIndex;
use bsl_search::worktree::{
    WorktreeBaselineFile, WorktreeQuery, WorktreeSharedHits, WorktreeVectorStatus,
};
use bsl_search::{fuse_smart, Embedder, FileKey, SearchHit, Store};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::ErrorData as McpError;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Candidates {
    lexical: Vec<SearchHit>,
    semantic: Vec<SearchHit>,
    reasons: BTreeSet<String>,
}

fn key(hit: &SearchHit) -> FileKey {
    FileKey::new(&hit.root_id, &hit.file_path)
}

fn project(mut hit: SearchHit, mapped: &FileKey) -> SearchHit {
    hit.root_id.clone_from(&mapped.root_id);
    hit.file_path.clone_from(&mapped.path);
    hit
}

impl Candidates {
    fn partial(&mut self, reason: &str) {
        self.reasons.insert(reason.to_owned());
    }

    fn persisted(
        &mut self,
        state: &SharedState,
        index: &SessionIndex,
        query: WorktreeQuery<'_>,
        embedder: Option<&Embedder>,
        cap: usize,
    ) {
        let engine = state.search_engine();
        let mut hashes = HashMap::new();
        // Pin the bytes that supplied each SQLite row, then release the engine before
        // opening the session files that are compared with those hashes.
        let include = |key: &FileKey, hash: &[u8]| {
            hashes.entry(key.clone()).or_insert_with(|| hash.to_vec());
            true
        };
        let resident = engine.try_snapshot();
        let result = if let Some(search) = resident.as_ref().and_then(|guard| guard.as_ref()) {
            if matches!(query, WorktreeQuery::Semantic(_))
                && !embedder
                    .zip(search.embedder_clone().as_ref())
                    .is_some_and(|(a, b)| a.same_worktree_profile(b))
            {
                self.partial("shared_embedding_profile_changed");
                return;
            }
            search.worktree_persisted_hits(query, cap, cap, include)
        } else if let (WorktreeQuery::Lexical(text), Some(path)) = (query, &index.shared_search_db)
        {
            Store::open_worktree_reader(path)
                .and_then(|store| store.worktree_lexical_hits(text, cap, cap, include))
        } else {
            self.partial("shared_index_unavailable");
            return;
        };
        drop(resident);
        match result {
            Ok(WorktreeSharedHits { hits, truncated }) => {
                let mut incomplete = truncated;
                let mut projected = HashMap::new();
                let out = match query {
                    WorktreeQuery::Lexical(_) => &mut self.lexical,
                    WorktreeQuery::Semantic(_) => &mut self.semantic,
                };
                for hit in hits {
                    let k = key(&hit);
                    let mapped = projected.entry(k.clone()).or_insert_with(|| {
                        index
                            .files
                            .shared_match(&k, hashes.get(&k)?)
                            .filter(|mapped| !index.files.modules.contains_key(mapped))
                    });
                    if let Some(mapped) = mapped {
                        out.push(project(hit, mapped));
                    } else {
                        incomplete = true;
                    }
                }
                if incomplete {
                    self.partial("shared_candidates_incomplete");
                }
            }
            Err(_) => self.partial("shared_index_unavailable"),
        }
    }

    fn actor<T>(&mut self, response: Result<T, BaselineCall>) -> Result<Option<T>, SearchFailure> {
        match response {
            Ok(value) => Ok(Some(value)),
            Err(BaselineCall::Withdrawn) => Err(SearchFailure::Cancelled),
            Err(BaselineCall::Failed(_)) => {
                self.partial("external_baseline_unavailable");
                Ok(None)
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per external baseline input: index, source, query, cancellation, vector, chunk profile and cap"
    )]
    fn external(
        &mut self,
        index: &SessionIndex,
        source: &ExternalBaselineService,
        cancel: &CancellationToken,
        query: &str,
        vector: Option<(&Embedder, &[f32])>,
        profile: Option<&Embedder>,
        cap: usize,
    ) -> Result<(), SearchFailure> {
        let Some((_, snapshot)) = self.actor(source.resolve_snapshot(cancel))?.flatten() else {
            self.partial("external_snapshot_unavailable");
            return Ok(());
        };
        let mut files = BTreeMap::<FileKey, Vec<(bool, SearchHit)>>::new();
        if let Some(rows) =
            self.actor(source.lexical_search(cancel, &snapshot.id.0, query, Some("code"), cap))?
        {
            if rows.len() == cap {
                self.partial("external_shortlist_limited");
            }
            for row in rows {
                let hit = SearchHit::from_lexical(&row);
                files.entry(key(&hit)).or_default().push((false, hit));
            }
        }
        if let Some((embedder, vector)) = vector {
            let rows = self
                .actor(source.semantic_search(
                    cancel,
                    &snapshot.id.0,
                    vector,
                    embedder.storage_identity(),
                    embedder.dim(),
                    Some("code"),
                    cap,
                ))?
                .unwrap_or_default();
            if rows.len() == cap {
                self.partial("external_shortlist_limited");
            }
            for row in rows {
                let hit = SearchHit {
                    collection: row.collection,
                    root_id: row.root_id,
                    file_path: row.path,
                    symbol_name: row.symbol_name,
                    kind: row.kind,
                    line_start: row.line_start,
                    line_end: row.line_end,
                    source_span: row.source_span,
                    text: String::new(),
                    score: row.score,
                };
                files.entry(key(&hit)).or_default().push((true, hit));
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        let keys: HashSet<_> = files.keys().cloned().collect();
        let published = index
            .shared_search_db
            .as_ref()
            .and_then(|path| Store::open_worktree_reader(path).ok())
            .and_then(|db| db.worktree_manifest_fingerprints(&snapshot, &keys).ok())
            .unwrap_or_default();
        self.qualify_external(
            files,
            &published,
            profile.or_else(|| vector.map(|(embedder, _)| embedder)),
            cancel,
            |key| {
                let (mapped, text) = index.files.shared_source(key)?;
                (!index.files.modules.contains_key(&mapped)).then_some((mapped, text))
            },
        )
    }

    fn qualify_external(
        &mut self,
        files: BTreeMap<FileKey, Vec<(bool, SearchHit)>>,
        published: &HashMap<FileKey, String>,
        profile: Option<&Embedder>,
        cancel: &CancellationToken,
        mut source: impl FnMut(&FileKey) -> Option<(FileKey, std::sync::Arc<str>)>,
    ) -> Result<(), SearchFailure> {
        for (key, rows) in files {
            if cancel.is_cancelled() {
                return Err(SearchFailure::Cancelled);
            }
            let verified = published.get(&key).and_then(|fingerprint| {
                let (mapped, text) = source(&key)?;
                let file = WorktreeBaselineFile::verify(&key, &text, fingerprint, profile)?;
                Some((mapped, file))
            });
            let Some((mapped, file)) = verified else {
                self.partial("external_file_unverified");
                continue;
            };
            for (semantic, row) in rows {
                if let Some(hit) = file.qualify(&row) {
                    let hits = if semantic { &mut self.semantic } else { &mut self.lexical };
                    hits.push(project(hit, &mapped));
                } else {
                    self.partial("external_chunk_unverified");
                }
            }
        }
        Ok(())
    }
}

fn vector_status(status: WorktreeVectorStatus) -> Value {
    let mut body = json!({"documents":status.documents,"embedded":status.embedded,
        "requests":status.usage.requests,"bytes":status.usage.bytes});
    if let Some(reason) = status.reason {
        body["reason"] = json!(reason.to_string());
    }
    body
}

pub(crate) fn with_worktree_status(
    mut result: CallToolResult,
    index: &SessionIndex,
) -> CallToolResult {
    let status = vector_status(index.search.status());
    if let Some(body) = result.structured_content.as_mut() {
        body["worktree_vectors"] = status.clone();
    }
    result.content.push(ContentBlock::text(format!("Worktree vectors: {status}")));
    result
}

fn check_generation(
    state: &SharedState,
    index: &SessionIndex,
    cancel: &CancellationToken,
) -> Result<(), SearchFailure> {
    if cancel.is_cancelled() {
        return Err(SearchFailure::Cancelled);
    }
    match state.worktree_index() {
        Ok(Some(live)) if std::ptr::eq(live.as_ref(), index) => Ok(()),
        Err(message) => Err(crate::worktree::refusal(message).into()),
        _ => Err(crate::worktree::refusal(crate::worktree::LOADING.to_owned()).into()),
    }
}

fn session_semantic_enabled(runtime: &SemanticRuntimeStatus) -> bool {
    matches!(
        runtime,
        SemanticRuntimeStatus::Ready
            | SemanticRuntimeStatus::Indexing
            | SemanticRuntimeStatus::OverlaySyncing
    )
}

/// Fuse while the session's saved generation is pinned. The query embeds once off the engine.
pub(crate) fn worktree_code(
    state: &SharedState,
    index: &SessionIndex,
    cancel: &CancellationToken,
    query: &str,
    limit: usize,
) -> Result<CallToolResult, SearchFailure> {
    let cancel_gate_token = cancel.clone();
    let _cancel_gate =
        stdx::read_gate::with_thread_cancel(move || cancel_gate_token.is_cancelled());
    check_generation(state, index, cancel)?;
    let limit = limit.min(50);
    let cap = direct_search_max_window(limit);
    let status = index.search.status();
    let mut candidates = Candidates::default();
    let baseline = state.baseline_view();
    ensure_workspace_search_allowed(baseline.configured.as_ref())?;
    let shared = !index.files.session_only();
    let local = state.workspace_search_mode() == WorkspaceSearchMode::SqliteLocal
        && baseline.external.is_none();
    // Per-file evidence proves each visible candidate. A missing row has no hash to compare
    // with the saved generation, even when the shared index reports its last pass complete.
    if shared {
        candidates.partial("shared_generation_coverage_unverified");
    }
    if status.embedded < status.documents {
        if let Some(reason) = status.reason {
            candidates.partial(&reason.to_string());
        }
    }
    let engine = state.search_engine();
    let mut facts = state.search_watch();
    let (embedder, shared_profile_ready, disk_epoch) = {
        let read = engine.disk_gate.try_read().map_err(|_| {
            McpError::internal_error("workspace_disk_busy", Some(json!({"retry":true})))
        })?;
        if shared && local {
            candidates.persisted(state, index, WorktreeQuery::Lexical(query), None, cap);
        }
        let resident = engine.try_snapshot();
        let search = resident.as_ref().and_then(|guard| guard.as_ref());
        if let Some(debt) =
            search.and_then(|s| s.workspace_overlay_debt().ok()).filter(|d| d.initialized)
        {
            facts.pending = debt.pending;
            facts.unread = debt.unread;
        } else {
            facts.overlay_unknown = facts.drift_watch.is_some();
        }
        let embedder = search.and_then(|s| s.embedder_clone()).or_else(|| {
            if resident.is_none() && status.embedded > 0 {
                index.search.query_embedder()
            } else {
                None
            }
        });
        let ready = if local {
            search.is_some_and(|s| s.worktree_semantic_ready().unwrap_or(false))
        } else {
            search.is_some_and(|s| {
                s.try_workspace_overlay_retry_signals().is_some_and(|signals| {
                    signals.initialized
                        && !signals.needs_full_rescan
                        && signals.pending_dirty_paths == 0
                        && signals.unread_keys == 0
                        && signals.unembedded_entries == 0
                })
            })
        };
        (embedder, shared && ready, read.epoch())
    };
    let runtime = state.semantic_runtime();
    let runtime = runtime
        .lock()
        .map_err(|_| McpError::internal_error("semantic_runtime_unavailable", None))?
        .clone();
    let mut failure = state
        .overlay_warmup()
        .lock()
        .ok()
        .and_then(|w| w.embedding_failure())
        .or_else(|| runtime.embedding_failure());
    let mut shared_semantic =
        runtime == SemanticRuntimeStatus::Ready && failure.is_none() && shared_profile_ready;
    if shared_semantic && !local {
        shared_semantic = match (baseline.external.as_ref(), embedder.as_ref()) {
            (Some(source), Some(embedder)) => {
                candidates.actor(source.embedding_identity(cancel))?.flatten().is_some_and(
                    |(model, dim)| model == embedder.storage_identity() && dim == embedder.dim(),
                )
            }
            _ => false,
        };
        if !shared_semantic {
            candidates.partial("external_embedding_profile_unverified");
        }
    }
    let can_embed = shared_semantic
        || (status.embedded > 0
            && failure.is_none()
            && session_semantic_enabled(&runtime)
            && embedder
                .as_ref()
                .is_some_and(|provider| index.search.accepts_query_profile(provider)));
    let mut question = None;
    if limit > 0 && !query.trim().is_empty() && can_embed {
        if let Some(embedder) = embedder.as_ref() {
            if cancel.is_cancelled() {
                return Err(SearchFailure::Cancelled);
            }
            match embed_unless_cancelled(embedder.clone(), query, cancel)? {
                Ok(value) => question = Some(value),
                Err(err) => failure = err.embedding_failure(),
            }
        }
    }
    if question.is_none() && (shared || status.documents > 0) {
        candidates.partial("semantic_search_unavailable");
    }
    if shared && !shared_semantic {
        candidates.partial("shared_semantic_unavailable");
    }
    check_generation(state, index, cancel)?;
    let vector = embedder.as_ref().zip(question.as_deref());
    if let Some((embedder, vector)) = vector {
        if index.search.accepts_query_profile(embedder) {
            let hits = index.search.semantic_hits(vector, cap);
            if hits.len() == cap && status.documents > cap {
                candidates.partial("session_shortlist_limited");
            }
            candidates.semantic.extend(hits);
        } else if status.embedded > 0 {
            candidates.partial("session_embedding_profile_changed");
        }
    }
    let shared_vector = vector.filter(|_| shared_semantic);
    if local {
        if let Some((embedder, vector)) = shared_vector {
            let _read = engine.disk_gate.try_read().map_err(|_| {
                McpError::internal_error("workspace_disk_busy", Some(json!({"retry":true})))
            })?;
            candidates.persisted(
                state,
                index,
                WorktreeQuery::Semantic(vector),
                Some(embedder),
                cap,
            );
        }
    } else if shared {
        if let Some(source) = baseline.external {
            candidates.external(
                index,
                &source,
                cancel,
                query,
                shared_vector,
                embedder.as_ref(),
                cap,
            )?;
        } else {
            candidates.partial("external_baseline_unavailable");
        }
    }
    let lexical = index.search.lexical_hits(query, cap);
    if lexical.len() == cap && status.documents > cap {
        candidates.partial("session_shortlist_limited");
    }
    candidates.lexical.extend(lexical);
    let answer = render(candidates, query, limit, &facts, status, failure, |key, symbol| {
        let session = index.files.modules.contains_key(key);
        let id = symbol
            .filter(|_| session)
            .and_then(|name| index.graph.method_id(key, name))
            .map(str::to_owned);
        (session, id)
    });
    check_generation(state, index, cancel)?;
    if !engine.disk_gate.is_current(disk_epoch) {
        return Err(McpError::internal_error(
            "workspace_disk_changed",
            Some(json!({"retry":true})),
        )
        .into());
    }
    Ok(answer)
}

fn render(
    mut candidates: Candidates,
    query: &str,
    limit: usize,
    facts: &super::WorkspaceFacts,
    status: WorktreeVectorStatus,
    failure: Option<bsl_search::EmbeddingFailure>,
    mut origin: impl FnMut(&FileKey, Option<&str>) -> (bool, Option<String>),
) -> CallToolResult {
    candidates.lexical.sort_by(|a, b| b.score.total_cmp(&a.score));
    candidates.semantic.sort_by(|a, b| b.score.total_cmp(&a.score));
    let hits = fuse_smart(&candidates.lexical, &candidates.semantic, query, limit);
    let mut rendered = format_code_hits(&hits, None, usize::MAX);
    for (row, fused) in rendered.hits.iter_mut().zip(&hits) {
        let object = row.as_object_mut().expect("code hit");
        // Bare method ids are meaningful in the ordinary graph only.
        object.remove("graph_id");
        let (session, id) = origin(&key(&fused.hit), object.get("symbol").and_then(Value::as_str));
        object.insert("origin".into(), json!(if session { "session" } else { "shared" }));
        if let Some(id) = id {
            object.insert("graph_id".into(), json!(id));
        }
    }
    let reason = candidates.reasons.into_iter().collect::<Vec<_>>().join(", ");
    let degraded = failure.as_ref().map(|f| f.code.as_str()).or({
        if !reason.is_empty() {
            Some(reason.as_str())
        } else if status.embedded < status.documents {
            Some("worktree semantic index incomplete")
        } else {
            None
        }
    });
    let mut answer =
        hits_response(String::new(), rendered, degraded, Envelope::Yes, "search_code", Some(facts));
    let body = answer.structured_content.as_mut().expect("search hit envelope");
    body["coverage"] = if reason.is_empty() {
        json!({"status":"complete","kind":"hybrid"})
    } else {
        json!({"status":"partial","kind":"hybrid","reason":reason})
    };
    body["worktree_vectors"] = vector_status(status);
    if let Some(failure) = failure {
        body["semantic_failure"] = json!(failure);
    }
    answer.content =
        vec![ContentBlock::text(serde_json::to_string(body).expect("JSON serializes"))];
    answer
}

#[cfg(test)]
mod tests {
    use super::super::test_support::code_hit;
    use super::*;
    use bsl_search::worktree::{WorktreeVectorError, WorktreeVectorUsage};

    fn status() -> WorktreeVectorStatus {
        WorktreeVectorStatus {
            documents: 1,
            embedded: 0,
            usage: WorktreeVectorUsage { requests: 1, bytes: 127 },
            reason: Some(WorktreeVectorError::BudgetExhausted),
        }
    }

    #[test]
    fn worktree_saved_vectors_cannot_reactivate_a_disabled_provider() {
        for runtime in [
            SemanticRuntimeStatus::Disabled,
            SemanticRuntimeStatus::Failed("offline".into()),
            SemanticRuntimeStatus::Stopped,
        ] {
            assert!(!session_semantic_enabled(&runtime));
        }
        assert!(session_semantic_enabled(&SemanticRuntimeStatus::Ready));
    }

    #[test]
    fn worktree_hit_origin_projection_and_session_id_are_mirrored() {
        let mut a = code_hit("CommonModules/A/Ext/Module.bsl", "Found", "procedure");
        a.root_id = "main".into();
        let k = FileKey::new("other-worktree", &a.file_path);
        let b = project(a.clone(), &k);
        let response = render(
            Candidates {
                lexical: vec![a, b],
                semantic: vec![],
                reasons: BTreeSet::from(["vector_budget_exhausted".into()]),
            },
            "Found",
            2,
            &super::super::WorkspaceFacts::default(),
            status(),
            None,
            |key, name| {
                let session = key.root_id == "other-worktree";
                (session, session.then(|| format!("session/{}", name.unwrap())))
            },
        );
        let body = response.structured_content.as_ref().unwrap();
        assert_eq!(body["total"], 2);
        let rows = body["hits"].as_array().unwrap();
        let local = rows.iter().find(|r| r["origin"] == "session").unwrap();
        assert_eq!(local["graph_id"], "session/Found");
        assert_eq!(local["root_id"], "other-worktree");
        assert_eq!(local["location"]["root_id"], "other-worktree");
        assert!(rows.iter().find(|r| r["origin"] == "shared").unwrap().get("graph_id").is_none());
        assert_eq!(body["coverage"]["status"], "partial");
        assert_eq!(body["worktree_vectors"]["bytes"], 127);
        assert!(body.get("freshness").is_some());
        assert_eq!(
            serde_json::from_str::<Value>(&response.content[0].as_text().unwrap().text).unwrap(),
            *body
        );
    }

    #[test]
    fn worktree_empty_results_preserve_coverage_and_traffic() {
        let mut candidates = Candidates::default();
        candidates.partial("external_file_unverified");
        let result = render(
            candidates,
            "absent",
            1,
            &super::super::WorkspaceFacts::default(),
            status(),
            None,
            |_, _| panic!("no hits to identify"),
        );
        let body = result.structured_content.unwrap();
        assert_eq!(body["shown"], 0);
        assert_eq!(body["total"], 0);
        assert_eq!(body["coverage"]["reason"], "external_file_unverified");
        assert_eq!(body["worktree_vectors"]["requests"], 1);
        assert_eq!(
            serde_json::from_str::<Value>(&result.content[0].as_text().unwrap().text).unwrap(),
            body
        );
    }
    #[test]
    fn worktree_external_rows_without_matching_files_never_enter_either_modality() {
        let path = "CommonModules/A/Ext/Module.bsl";
        let a = code_hit(path, "old", "procedure");
        let b = project(a.clone(), &FileKey::new("other", path));
        let ak = key(&a);
        let bk = key(&b);
        let inputs = BTreeMap::from([
            (ak.clone(), vec![(false, a.clone()), (true, a)]),
            (bk.clone(), vec![(false, b)]),
        ]);
        let fingerprints = HashMap::from([(ak.clone(), "another file revision".into())]);
        let mut candidates = Candidates::default();
        candidates
            .qualify_external(inputs, &fingerprints, None, &CancellationToken::new(), |k| {
                assert_eq!(k, &ak, "an unproven remote path is never opened");
                Some((FileKey::new("new-root", path), "Процедура Своя()\nКонецПроцедуры".into()))
            })
            .unwrap();
        assert!(candidates.semantic.is_empty());
        assert!(candidates.lexical.is_empty());
        assert!(candidates.reasons.contains("external_file_unverified"));
    }
}
