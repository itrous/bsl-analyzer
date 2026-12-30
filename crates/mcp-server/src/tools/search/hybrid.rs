use super::lexical::{lexical_code_hits_with_snapshot, DottedMethodQuery, BASELINE_UNAVAILABLE};
use super::render::{
    code_hit_blocks, failure_hits_response, format_rooted_code_hits, hits_response,
    no_hits_response, not_ready_with_failure, Envelope, WorkspaceFacts,
};
use super::semantic::semantic_code_hits_with_snapshot;
use super::status::search_not_ready;
use super::types::{
    CodeHits, HitRoots, MissingIndex, SearchFailure, SemanticUnavailable, HYBRID_FETCH_MULTIPLIER,
    INDEX_BUILDING,
};
use crate::baseline::{ConfiguredBaselineStatus, ExternalBaselineService};
use crate::state::{SemanticRuntimeStatus, WorkspaceSearchMode};
use bsl_search::{fuse_smart, EmbeddingFailure, FusedHit, IndexProgress};
use rmcp::model::CallToolResult;
use rmcp::ErrorData as McpError;
use serde_json::json;
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// The one-line legend above the hits: what `[L]` / `[S]` / `[L+S]` mean.
const MODALITY_LEGEND: &str = "Modality tag per hit: [L] lexical-only · [S] semantic-only · [L+S] found by both (cross-modal agreement).\n";

/// What the hits may spend, once this profile's own wrapping is set aside: the legend above
/// them and the degradation note, which is carried THREE times — as the trailing text line, as
/// the envelope's `degraded`, and as the `modality_degraded` reason's `detail` in the
/// freshness block. (The envelope's fixed keys are charged by the renderer itself; only the
/// note grows with its own length, so it is charged here, where that length is known.) Sizing
/// the hits against the full budget and only then wrapping them in all this is how a response
/// ends up over its ceiling while reporting `budget_exhausted: false`.
fn hits_budget(max_output_tokens: usize, note: Option<&str>, facts: &WorkspaceFacts) -> usize {
    let reserved = MODALITY_LEGEND.len()
        + note.map_or(0, |note| note.len() * 3 + "-- {} --\n".len())
        + facts.envelope_bytes();
    max_output_tokens.saturating_sub(reserved.div_ceil(4))
}

/// The unified code search: run lexical and semantic, fuse by `fuse_smart` (exact-symbol tier
/// then semantic tail), and degrade to lexical (with a trailing note) when semantic cannot serve.
/// This is what the `search_code` action dispatches to.
// This is the tool-dispatch boundary: each argument is an independent runtime handle or
// per-request value pulled straight from `SharedState`, with no natural sub-grouping that a
// context struct would not make more obscure than the flat list.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // unmanaged, uncancellable compatibility wrapper for tests
pub fn hybrid_code(
    engine: &crate::state::SharedSearchEngine,
    semantic_runtime: &Arc<Mutex<SemanticRuntimeStatus>>,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    index_progress: &IndexProgress,
    query: &str,
    limit: usize,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    hybrid_code_cancellable(
        engine,
        &CancellationToken::new(),
        semantic_runtime,
        None,
        workspace_search_mode,
        configured_baseline,
        external_baseline,
        index_progress,
        query,
        limit,
        max_output_tokens,
        WorkspaceFacts::default(),
        None,
    )
    .map_err(|failure| match failure {
        SearchFailure::Error(error) => error,
        SearchFailure::Cancelled => McpError::internal_error("request cancelled", None),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn hybrid_code_cancellable(
    engine: &crate::state::SharedSearchEngine,
    cancel: &CancellationToken,
    semantic_runtime: &Arc<Mutex<SemanticRuntimeStatus>>,
    overlay_failure: Option<EmbeddingFailure>,
    workspace_search_mode: WorkspaceSearchMode,
    configured_baseline: Option<&ConfiguredBaselineStatus>,
    external_baseline: Option<Arc<ExternalBaselineService>>,
    index_progress: &IndexProgress,
    query: &str,
    limit: usize,
    max_output_tokens: usize,
    watch: WorkspaceFacts,
    missing: Option<MissingIndex>,
) -> Result<CallToolResult, SearchFailure> {
    let mut failure = overlay_failure.or_else(|| semantic_runtime.lock().ok()?.embedding_failure());
    // Over-fetch each modality so a hit ranked just outside `limit` in one but boosted by the
    // other can still surface after fusion.
    let fetch = limit.saturating_mul(HYBRID_FETCH_MULTIPLIER).max(limit);

    let (lexical, resolved_snapshot) = lexical_code_hits_with_snapshot(
        engine,
        cancel,
        workspace_search_mode.clone(),
        configured_baseline,
        external_baseline.clone(),
        query,
        fetch,
    )?;
    let (lex_hits, lex_roots, overlay) = match lexical {
        CodeHits::Ready { hits, roots, overlay } => (hits, roots, overlay),
        // Lexical is the floor: if it cannot serve yet, the whole search cannot — return a
        // structured not-ready envelope (machine status + live counters + retry hint),
        // matching the graph tool, rather than a bare sentence a poller must parse.
        CodeHits::Pending(message) => {
            return Ok(not_ready_with_failure(
                search_not_ready(&message, index_progress, "search_code"),
                failure,
            ));
        }
        // Lexical search is always available, so it never reports a semantic shortfall; treat
        // it defensively as an empty slot.
        CodeHits::NoIndex | CodeHits::Unavailable(_) => {
            let detail = match &missing {
                None => INDEX_BUILDING,
                Some(MissingIndex::Awaited(message)) => message,
                // The baseline serves without a local index, so here waiting is still worth it.
                Some(_) if external_baseline.is_some() => BASELINE_UNAVAILABLE,
                Some(MissingIndex::Refused { reason_code, message }) => {
                    let mut data = json!({"reasonCode": reason_code});
                    if let Some(failure) = failure {
                        data["semantic_failure"] = json!(failure);
                    }
                    return Err(McpError::internal_error(message.clone(), Some(data)).into());
                }
            };
            return Ok(not_ready_with_failure(
                search_not_ready(detail, index_progress, "search_code"),
                failure,
            ));
        }
    };

    // Between the modalities: the lexical answer is worth nothing to a caller that has
    // gone, and the semantic half is the expensive one.
    if cancel.is_cancelled() {
        return Err(SearchFailure::Cancelled);
    }
    let semantic = if let Some(failure) = failure {
        CodeHits::Unavailable(SemanticUnavailable::EmbeddingFailed(failure))
    } else {
        semantic_code_hits_with_snapshot(
            engine,
            cancel,
            semantic_runtime,
            workspace_search_mode,
            configured_baseline,
            external_baseline,
            query,
            fetch,
            resolved_snapshot,
        )?
    };

    let mut sem_roots = None;
    let (mut hits, sem_hits, note): (Vec<FusedHit>, Vec<bsl_search::SearchHit>, Option<String>) =
        match semantic {
            CodeHits::Ready { hits: mut sem_hits, roots, .. } => {
                sem_roots = roots;
                drop_votes_for_moved_files(
                    &lex_hits,
                    lex_roots.as_ref(),
                    &mut sem_hits,
                    sem_roots.as_ref(),
                );
                let fused = fuse_smart(&lex_hits, &sem_hits, query, limit);
                (fused, sem_hits, None)
            }
            // Semantic could not serve — degrade to lexical-only by fusing against an empty semantic
            // list, so the exact-symbol tier still floats. Surface the precise upstream pending reason
            // (overlay warmup, local RAG indexing, or index build) verbatim rather than collapsing
            // them to one generic note.
            CodeHits::Pending(message) => {
                (fuse_smart(&lex_hits, &[], query, limit), Vec::new(), Some(message))
            }
            CodeHits::NoIndex => {
                let note = match missing {
                    None => INDEX_BUILDING.to_owned(),
                    Some(
                        MissingIndex::Awaited(message) | MissingIndex::Refused { message, .. },
                    ) => message,
                };
                (fuse_smart(&lex_hits, &[], query, limit), Vec::new(), Some(note))
            }
            CodeHits::Unavailable(reason) => {
                failure = failure.or(reason.embedding_failure());
                (fuse_smart(&lex_hits, &[], query, limit), Vec::new(), Some(reason.note()))
            }
        };
    promote_dotted_method_definitions(query, &lex_hits, &sem_hits, &mut hits, limit);
    hits.truncate(limit);
    let roots = HitRoots { lexical: lex_roots.as_ref(), semantic: sem_roots.as_ref() };
    let (pending, unread) = overlay.unwrap_or_default();
    // Unknown is not zero: an answer served past the overlay cannot vouch for what it owes.
    let overlay_unknown = overlay.is_none() && watch.drift_watch.is_some();
    let facts = WorkspaceFacts { pending, unread, overlay_unknown, ..watch };

    if let Some(failure) = failure {
        return Ok(failure_hits_response(
            code_hit_blocks(&hits, roots),
            MODALITY_LEGEND,
            note.as_deref(),
            Envelope::Yes,
            "search_code",
            failure,
            max_output_tokens,
            Some(&facts),
        ));
    }

    if hits.is_empty() {
        // The text stays the bare sentence it has always been; the degradation reaches a
        // machine consumer through the envelope, where an empty list plus `degraded` reads as
        // "half the search was down" rather than "there is nothing".
        return Ok(no_hits_response(note.as_deref(), Envelope::Yes, "search_code", Some(&facts)));
    }

    Ok(assemble_code_response(&hits, roots, note.as_deref(), max_output_tokens, &facts))
}

/// Drop the semantic hits that would confirm a lexical hit of another file.
///
/// A root keeps its id when its directory changes, so after a transition between the two
/// modalities one key names a file of the old directory in the lexical answer and a file of the
/// new one in the semantic answer. Only one record per key is shown, and it is the lexical one.
fn drop_votes_for_moved_files(
    lex_hits: &[bsl_search::SearchHit],
    lex_roots: Option<&bsl_search::WorkspaceRoots>,
    sem_hits: &mut Vec<bsl_search::SearchHit>,
    sem_roots: Option<&bsl_search::WorkspaceRoots>,
) {
    if lex_hits.is_empty() || sem_hits.is_empty() {
        return;
    }
    let (Some(lex_roots), Some(sem_roots)) = (lex_roots, sem_roots) else { return };
    let moved = lex_roots.moved_directory_root_ids(sem_roots);
    if moved.is_empty() {
        return;
    }
    let found: std::collections::HashSet<_> = lex_hits.iter().map(bsl_search::fusion_key).collect();
    sem_hits.retain(|hit| {
        let key = bsl_search::fusion_key(hit);
        !moved.contains(&key.1.root_id) || !found.contains(&key)
    });
}

/// Promote exact method definitions for a lone dotted `Module.Method` query to the top of
/// fused `search_code` hits, checking the full pre-truncation `sem_hits` list so `Both`
/// modality is preserved even when `limit` is smaller than the semantic rank.
fn promote_dotted_method_definitions(
    query: &str,
    lex_hits: &[bsl_search::SearchHit],
    sem_hits: &[bsl_search::SearchHit],
    fused: &mut Vec<FusedHit>,
    limit: usize,
) {
    let Some(target) = DottedMethodQuery::parse(query) else {
        return;
    };
    let defs: Vec<&bsl_search::SearchHit> =
        lex_hits.iter().filter(|h| target.matches_hit(h)).collect();
    if defs.is_empty() {
        return;
    }
    let semantic_keys: std::collections::HashSet<_> =
        sem_hits.iter().map(bsl_search::fusion_key).collect();
    let mut seen = std::collections::HashSet::new();
    let mut ordered = Vec::with_capacity(fused.len() + defs.len());
    for def in defs {
        let k = bsl_search::fusion_key(def);
        if seen.insert(k.clone()) {
            let modality = if semantic_keys.contains(&k) {
                bsl_search::Modality::Both
            } else {
                bsl_search::Modality::Lexical
            };
            ordered.push(FusedHit { hit: def.clone(), modality });
        }
    }
    for item in std::mem::take(fused) {
        if seen.insert(bsl_search::fusion_key(&item.hit)) {
            ordered.push(item);
        }
    }
    ordered.truncate(limit);
    *fused = ordered;
}

/// The served response: the legend, the hits sized against what the wrapping will spend, the
/// degradation note, the envelope.
///
/// Split out from [`hybrid_code`] so a test can choose the note's LENGTH: in production the
/// note is picked by whichever subsystem was down, and the longest of them — the
/// embedding-identity mismatch, some 230 characters — needs a live baseline with a
/// conflicting model to provoke. Since the note is charged to the budget by its length, a
/// ceiling checked only against the short notes is a ceiling checked at one point.
fn assemble_code_response(
    hits: &[FusedHit],
    roots: HitRoots<'_>,
    note: Option<&str>,
    max_output_tokens: usize,
    facts: &WorkspaceFacts,
) -> CallToolResult {
    // Explain the per-hit modality tag once, up front — a leading line does not shift the
    // per-hit `graph_id:` parsing (which is relative to each `#N` line).
    let mut out = String::from(MODALITY_LEGEND);
    let rendered =
        format_rooted_code_hits(hits, roots, hits_budget(max_output_tokens, note, facts));
    out.push_str(&rendered.text);
    if let Some(note) = note {
        // Append AFTER the hit lines — never before — so a client parsing `graph_id:` lines
        // positionally is not shifted.
        let _ = writeln!(out, "-- {note} --");
    }
    hits_response(out, rendered, note, Envelope::Yes, "search_code", Some(facts))
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::lexical::lexical_code_hits;
    use super::super::semantic::semantic_code_hits;
    use super::super::test_support::{code_hit, retryable_postgres_source};
    use super::{assemble_code_response, drop_votes_for_moved_files, hybrid_code};
    use crate::baseline::ConfiguredBaselineStatus;
    use crate::state::{SemanticRuntimeStatus, WorkspaceSearchMode};
    use bsl_search::{FileKey, FusedHit, IndexProgress, Modality, SearchEngine};
    use project_model::{ResolvedWorkspaceBaselineSupport, SearchBaselineSupportState};
    use rmcp::model::ErrorCode;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use tokio_util::sync::CancellationToken;

    pub(in crate::tools::search) fn assert_all_search_modes_are_resident_only_under_held_lease() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура Базовая()\nКонецПроцедуры").unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(workspace);
        cache.ensure().unwrap();
        let mut engine = SearchEngine::fts_only(&cache.search_db_path()).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();
        engine.enable_workspace_watcher_mode();

        let key = FileKey::configuration("CommonModule.bsl");
        fs::write(&file, "Процедура Предыдущая()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        let capture = engine.capture_point_refresh(bsl_search::POINT_BATCH_KEYS).unwrap().unwrap();
        let reader = bsl_search::Store::open_reader(capture.db_path()).unwrap();
        let mut batch = capture.prepare(&reader, &|| false).unwrap();
        engine.publish_point_refresh(&mut batch).unwrap();
        let before_hash = engine.store().file_hash(&key.root_id, &key.path).unwrap();

        let lease = crate::workspace_lease::WorkspaceLease::claim(workspace);
        let shared = crate::state::shared_engine(Some(engine));
        let failed = Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("test".to_owned())));

        fs::write(&file, "Процедура Новая()\nКонецПроцедуры").unwrap();
        shared.lock().unwrap().as_ref().unwrap().mark_workspace_path_dirty(&file).unwrap();
        let held_lease = lease.hold_file_lock_for_test();
        let started = std::time::Instant::now();
        let fences = lease.disk_checks_on_this_thread();

        let lexical = lexical_code_hits(
            &shared,
            &CancellationToken::new(),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            "Предыдущая",
            10,
        )
        .unwrap();
        let semantic = semantic_code_hits(
            &shared,
            &CancellationToken::new(),
            &failed,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            "Предыдущая",
            10,
        )
        .unwrap();
        assert_eq!(
            lease.disk_checks_on_this_thread(),
            fences,
            "the lexical search consulted the lease it was denied, so it would wait on it"
        );
        if cfg!(timing_contract) {
            assert!(started.elapsed() < std::time::Duration::from_millis(500));
        }
        drop(held_lease);
        let hybrid = hybrid_code(
            &shared,
            &failed,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "Предыдущая",
            10,
            usize::MAX,
        )
        .unwrap();

        let super::super::types::CodeHits::Ready { hits, .. } = lexical else {
            panic!("lexical search must serve the resident snapshot")
        };
        assert!(hits.iter().any(|hit| hit.symbol_name == "Предыдущая"));
        assert!(matches!(semantic, super::super::types::CodeHits::Unavailable(_)));
        let hybrid_text = hybrid.content[0].as_text().unwrap().text.as_str();
        assert!(hybrid_text.contains("Предыдущая"), "{hybrid_text}");
        assert!(!hybrid_text.contains("Новая"), "{hybrid_text}");
        assert!(!lease.is_superseded());

        let guard = shared.lock().unwrap();
        let engine = guard.as_ref().unwrap();
        assert!(engine.workspace_overlay_dirty_paths().unwrap().contains(&key));
        assert_eq!(engine.store().file_hash(&key.root_id, &key.path).unwrap(), before_hash);
        let snapshot = engine.workspace_overlay_snapshot().unwrap();
        assert!(snapshot.lexical_documents.iter().any(|doc| doc.symbol_name == "Предыдущая"));
        assert!(!snapshot.lexical_documents.iter().any(|doc| doc.symbol_name == "Новая"));
    }

    /// The configuration keeps its id wherever its directory is, so the two answers below name
    /// two files by one key and the semantic one confirms nothing. A key the lexical answer does
    /// not hold stays, and so does everything when both answers come from one table.
    #[test]
    fn a_semantic_hit_of_a_moved_root_does_not_confirm_a_lexical_one() {
        let root = std::path::Path::new("/repo");
        let (before, _) = bsl_search::WorkspaceRoots::build(root, &root.join("old"), &[]);
        let (after, _) = bsl_search::WorkspaceRoots::build(root, &root.join("new"), &[]);
        let hit = |symbol: &str| code_hit("CommonModules/М/Ext/Module.bsl", symbol, "procedure");
        let lexical = [hit("Общий")];
        let kept = |semantic_roots| {
            let mut semantic = vec![hit("Общий"), hit("Другой")];
            drop_votes_for_moved_files(
                &lexical,
                Some(&before),
                &mut semantic,
                Some(semantic_roots),
            );
            semantic.into_iter().map(|hit| hit.symbol_name).collect::<Vec<_>>()
        };
        assert_eq!(kept(&after), ["Другой"]);
        assert_eq!(kept(&before), ["Общий", "Другой"], "control: nothing moved");
    }

    /// Renaming an extension without moving its canonical directory still points at the same file:
    /// the semantic hit must keep confirming the lexical hit and keep its semantic rank.
    #[test]
    fn renaming_an_extension_without_moving_its_directory_preserves_semantic_confirmation() {
        let workspace = std::path::Path::new("/repo");
        let ext = workspace.join("ext");
        let (base, _) = bsl_search::WorkspaceRoots::build(
            workspace,
            &workspace.join("cf"),
            std::slice::from_ref(&ext),
        );
        let named =
            |name: &str| base.clone().with_extension_names(&[(name.to_owned(), ext.clone())]);

        let mut hit_a = code_hit("CommonModules/М/Ext/Module.bsl", "А", "procedure");
        hit_a.root_id = "ext".to_owned();
        let lexical = [hit_a.clone()];
        let mut semantic =
            vec![hit_a, code_hit("CommonModules/Б/Ext/Module.bsl", "Б", "procedure")];
        drop_votes_for_moved_files(
            &lexical,
            Some(&named("Fix")),
            &mut semantic,
            Some(&named("Patch")),
        );
        let fused = bsl_search::fuse_smart(&lexical, &semantic, "проведение документа", 1);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].hit.symbol_name, "А");
        assert_eq!(fused[0].modality, Modality::Both);
    }

    /// End-to-end fusion and rendering across a moved configuration root: the colliding hit stays
    /// lexical-only and anchors under the lexical table, while a unique semantic hit anchors under
    /// the semantic table.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "the fixture spells POSIX absolute paths, which are not absolute on Windows"
    )]
    fn moved_root_keeps_colliding_hit_lexical_and_anchors_each_modality_to_its_own_table() {
        let workspace = std::path::Path::new("/repo");
        let (before, _) = bsl_search::WorkspaceRoots::build(workspace, &workspace.join("old"), &[]);
        let (after, _) = bsl_search::WorkspaceRoots::build(workspace, &workspace.join("new"), &[]);
        let module = "CommonForms/Форма/Ext/Form/Module.bsl";
        let lexical = [code_hit(module, "Общий", "procedure")];
        let mut semantic =
            vec![code_hit(module, "Общий", "procedure"), code_hit(module, "Новый", "procedure")];

        drop_votes_for_moved_files(&lexical, Some(&before), &mut semantic, Some(&after));
        let fused = bsl_search::fuse_smart(&lexical, &semantic, "форма модуля", 10);
        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].hit.symbol_name, "Новый");
        assert_eq!(fused[0].modality, Modality::Semantic);
        assert_eq!(fused[1].hit.symbol_name, "Общий");
        assert_eq!(fused[1].modality, Modality::Lexical);

        let rendered = super::super::render::format_rooted_code_hits(
            &fused,
            super::HitRoots { lexical: Some(&before), semantic: Some(&after) },
            usize::MAX,
        );
        let ids: Vec<_> =
            rendered.hits.iter().map(|hit| hit["graph_id"].as_str().map(str::to_owned)).collect();
        assert_eq!(
            ids,
            [
                Some(format!("method/file/new/{module}::Новый")),
                Some(format!("method/file/old/{module}::Общий")),
            ]
        );
    }

    #[test]
    fn hybrid_serves_lexical_while_semantic_indexing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура ПроверитьИНН()\nКонецПроцедуры")
            .unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        let result = hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Indexing)),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();
        let text = result.content[0].as_text().expect("text content").text.as_str();

        assert!(text.contains("ПроверитьИНН"), "{text}");
        assert!(text.contains("-- RAG semantic index is still building"), "{text}");
    }

    #[test]
    fn hybrid_degrades_to_lexical_with_note_when_semantic_runtime_failed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура ПроверитьИНН()\nКонецПроцедуры")
            .unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        let result = hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("overlay sync failed".to_owned()))),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();
        let text = result.content[0].as_text().expect("text content").text.as_str();

        assert!(text.contains("ПроверитьИНН"), "{text}");
        assert!(text.contains("-- semantic skipped: runtime initialization failed --"), "{text}");
    }

    #[test]
    fn hybrid_degrade_note_follows_hit_lines_and_empty_results_suppress_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура ПроверитьИНН()\nКонецПроцедуры")
            .unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        let engine = crate::state::shared_engine(Some(engine));
        let failed = Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("boom".to_owned())));

        let hit_result = hybrid_code(
            &engine,
            &failed,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();
        let text = hit_result.content[0].as_text().expect("text").text.as_str();
        let hit_pos = text.find("ПроверитьИНН").expect("hit line present");
        let note_pos = text.find("-- semantic skipped").expect("note present");
        assert!(note_pos > hit_pos, "note must trail the hit lines: {text}");

        let empty_result = hybrid_code(
            &engine,
            &failed,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "несуществующийидентификатор",
            10,
            usize::MAX,
        )
        .unwrap();
        let empty_text = empty_result.content[0].as_text().expect("text").text.as_str();
        assert_eq!(empty_text, "No results found.");
        assert!(!empty_text.contains("--"), "no trailing note without hits: {empty_text}");
        // The text says nothing about the degradation, but a machine consumer must not read
        // this as "the configuration has no such code": half the search was down.
        let empty_body = empty_result.structured_content.as_ref().expect("structured envelope");
        assert_eq!(empty_body["hits"], serde_json::json!([]));
        assert_eq!(empty_body["degraded"], "semantic skipped: runtime initialization failed");
    }

    /// The same ceiling, measured where it depends on a value that GROWS: the degradation
    /// note rides the response three times — the trailing text line, the envelope's
    /// `degraded`, and the `modality_degraded` reason's `detail` — so a charge that does not
    /// scale with its length lets a long note push the answer past the ceiling while it still
    /// reports `budget_exhausted: false`. Production notes run from 44 characters (a runtime
    /// that failed to start) to some 230 (the embedding-identity mismatch), and a ceiling
    /// checked only at the short end is a ceiling checked at one point.
    #[test]
    fn a_long_degradation_note_is_charged_to_the_budget_that_carries_it() {
        let hits: Vec<FusedHit> = (1..=6)
            .map(|i| FusedHit {
                hit: code_hit(
                    &format!("CommonModules/Модуль{i}/Ext/Module.bsl"),
                    "ПроверитьИНН",
                    "procedure",
                ),
                modality: Modality::Lexical,
            })
            .collect();

        let mut saw_complete_answer = false;
        for note_length in [44usize, 230, 800] {
            let note = "с".repeat(note_length);
            for budget in (50usize..=2000).step_by(25) {
                let result = assemble_code_response(
                    &hits,
                    super::HitRoots::default(),
                    Some(&note),
                    budget,
                    &super::WorkspaceFacts::default(),
                );
                let text = result.content[0].as_text().expect("text").text.as_str();
                let body = result.structured_content.as_ref().expect("structured");
                let size = text.len() + serde_json::to_string(body).unwrap().len();

                if body.get("budget_exhausted").is_none() {
                    saw_complete_answer = true;
                    assert!(
                        size <= budget * 4,
                        "note of {note_length} chars, budget {budget}: {size} chars shipped \
                         as a complete answer",
                    );
                }
            }
        }
        assert!(
            saw_complete_answer,
            "the sweep must include answers that fit, or it proves nothing"
        );
    }

    #[test]
    fn the_whole_response_stays_within_the_budget_it_was_given() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        for i in 1..=6 {
            fs::write(
                workspace.join(format!("Модуль{i}.bsl")),
                "Процедура ПроверитьИНН()\n\tВозврат;\nКонецПроцедуры",
            )
            .unwrap();
        }
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        let engine = crate::state::shared_engine(Some(engine));

        // A sweep across the boundary where the hits alone fit but the assembled response does
        // not — the case that overshoots when only the hit blocks are sized. It has to reach
        // past a whole answer as well, or the ceiling is never observed being met: these hits
        // are workspace-root modules, so each carries a path-keyed `graph_id` off the engine's
        // own root table, and a complete listing of six runs to some 1_300 tokens.
        let mut saw_complete_answer = false;
        for budget in [200usize, 400, 700, 875, 1000, 1200, 1400, 1800] {
            let result = hybrid_code(
                &engine,
                &Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("boom".to_owned()))),
                WorkspaceSearchMode::SqliteLocal,
                None,
                None,
                &IndexProgress::new(),
                "ПроверитьИНН",
                10,
                budget,
            )
            .unwrap();

            let text = result.content[0].as_text().expect("text").text.as_str();
            let body = result.structured_content.as_ref().expect("structured");
            let size = text.len() + serde_json::to_string(body).unwrap().len();

            // The flag's whole contract: absent means "this answer fits the ceiling you set".
            // Everything the response carries counts — legend, hits, degradation note, envelope
            // — not just the hit blocks that were measured while rendering.
            if body.get("budget_exhausted").is_none() {
                saw_complete_answer = true;
                assert!(
                    size <= budget * 4,
                    "budget {budget}: {size} chars shipped as a complete answer: {text}",
                );
            }
        }
        assert!(
            saw_complete_answer,
            "the sweep must include budgets that fit, or it proves nothing"
        );
    }

    #[test]
    fn hybrid_hits_carry_the_structured_listing_beside_the_text() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(
            workspace.join("CommonModule.bsl"),
            "Процедура ПроверитьИНН()\n\tВозврат;\nКонецПроцедуры",
        )
        .unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        let result = hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Failed("boom".to_owned()))),
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &IndexProgress::new(),
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();

        let text = result.content[0].as_text().expect("text mirror").text.as_str();
        assert!(text.starts_with("Modality tag per hit:"), "text listing unchanged: {text}");

        let body = result.structured_content.as_ref().expect("structured listing");
        assert_eq!(body["schema_version"], "10");
        assert_eq!(body["action"], "search_code");
        let hits = body["hits"].as_array().expect("hits array");
        assert_eq!(hits.len(), body["shown"].as_u64().unwrap() as usize);
        assert_eq!(body["total"], serde_json::json!(hits.len()));
        assert!(body.get("budget_exhausted").is_none(), "nothing was cut: {body}");
        assert_eq!(body["degraded"], "semantic skipped: runtime initialization failed");

        let first = &hits[0];
        assert_eq!(first["rank"], 1);
        assert_eq!(first["modality"], "L");
        assert_eq!(first["path"], "CommonModule.bsl");
        assert_eq!(first["symbol"], "ПроверитьИНН");
        // Every structured field is also on screen, so the two views cannot drift apart.
        assert!(text.contains(first["path"].as_str().unwrap()), "{text}");
        assert!(text.contains(first["symbol"].as_str().unwrap()), "{text}");
    }

    #[test]
    fn hybrid_code_not_ready_returns_structured_envelope() {
        let engine: crate::state::SharedSearchEngine = crate::state::shared_engine(None);
        let runtime = Arc::new(Mutex::new(SemanticRuntimeStatus::Ready));
        let progress = Arc::new(IndexProgress::default());
        let _pass = progress.begin_pass();
        let token = _pass.token();
        token.set_totals(0, 100, 10);
        token.advance(40, 4);

        let result = hybrid_code(
            &engine,
            &runtime,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &progress,
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();

        let body = result.structured_content.as_ref().expect("structured not-ready envelope");
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["retry_after_ms"], 1500);
        assert_eq!(body["progress"]["active"], true);
        assert_eq!(body["progress"]["pct"], 40);
        assert_eq!(body["progress"]["chunks"]["done"], 40);
        assert_eq!(body["progress"]["batches"]["total"], 10);

        let text = result.content[0].as_text().expect("text mirror").text.as_str();
        let mirror: serde_json::Value =
            serde_json::from_str(text).expect("text mirror must be valid JSON");
        assert_eq!(&mirror, body, "text mirror must match structuredContent");
    }

    #[test]
    fn hybrid_code_not_ready_omits_counters_when_inactive() {
        let engine: crate::state::SharedSearchEngine = crate::state::shared_engine(None);
        let runtime = Arc::new(Mutex::new(SemanticRuntimeStatus::Ready));
        let progress = Arc::new(IndexProgress::default());
        let mut pass = progress.begin_pass();
        pass.token().set_totals(0, 100, 1);
        pass.token().advance(100, 1);
        pass.finish(bsl_search::IndexPassState::Ready);

        let result = hybrid_code(
            &engine,
            &runtime,
            WorkspaceSearchMode::SqliteLocal,
            None,
            None,
            &progress,
            "ПроверитьИНН",
            10,
            usize::MAX,
        )
        .unwrap();

        let body = result.structured_content.as_ref().expect("structured not-ready envelope");
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["progress"]["active"], false);
        assert!(body["progress"]["pct"].is_null(), "no stale pct when inactive: {body}");
        assert!(body["progress"]["chunks"].is_null(), "no stale counters when inactive: {body}");
    }

    #[test]
    fn code_search_returns_structured_error_when_workspace_branch_is_expired() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("workspace-search.db");
        let engine = crate::state::shared_engine(Some(SearchEngine::fts_only(&db_path).unwrap()));
        let configured = ConfiguredBaselineStatus {
            backend: "postgres",
            selection: "workspace branch feature/demo -> branch develop -> branch vendor".to_owned(),
            issue: None,
            support: Some(ResolvedWorkspaceBaselineSupport {
                state: SearchBaselineSupportState::Expired,
                workspace_branch: Some("feature/demo".to_owned()),
                selected_branch: Some("develop".to_owned()),
                snapshot_age_days: 45,
                stale_after_days: 21,
                expire_after_days: 30,
                reason: "workspace branch 'feature/demo' uses shared baseline branch 'develop' published 45 days ago".to_owned(),
            }),
        };

        let error = hybrid_code(
            &engine,
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Disabled)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&configured),
            None,
            &IndexProgress::new(),
            "Процедура",
            10,
            usize::MAX,
        )
        .unwrap_err();

        assert!(error.message.contains("expired"));
        assert!(error.message.contains("Update the branch from develop"));
    }

    #[test]
    fn code_search_rejects_local_fallback_when_postgres_baseline_is_unavailable() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура ТестоваПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        let error = hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Disabled)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&ConfiguredBaselineStatus {
                backend: "postgres",
                selection: "branch main".to_owned(),
                issue: Some("failed to resolve PostgreSQL reader credentials".to_owned()),
                support: None,
            }),
            None,
            &IndexProgress::new(),
            "ТестоваПроцедура",
            10,
            usize::MAX,
        )
        .unwrap_err();

        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert!(error.message.contains("Shared baseline is unavailable"));
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("reasonCode"))
                .and_then(|value| value.as_str()),
            Some("baseline_unavailable")
        );
    }

    #[test]
    #[cfg_attr(windows, ignore = "posix-fixture: the credential helper is an sh script")]
    fn code_search_surfaces_retry_exhausted_external_baseline_errors() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура ТестоваПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        let error = hybrid_code(
            &crate::state::shared_engine(Some(engine)),
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Disabled)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&ConfiguredBaselineStatus {
                backend: "postgres",
                selection: "branch main".to_owned(),
                issue: None,
                support: None,
            }),
            Some(retryable_postgres_source()),
            &IndexProgress::new(),
            "ТестоваПроцедура",
            10,
            usize::MAX,
        )
        .unwrap_err();

        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR, "{}", error.message);
        assert!(error.message.contains("external baseline error"));
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("reasonCode"))
                .and_then(|value| value.as_str()),
            Some("refresh_retry_exhausted")
        );
    }

    #[test]
    #[cfg_attr(windows, ignore = "posix-fixture: the credential helper is an sh script")]
    fn code_search_surfaces_retry_exhausted_errors_for_empty_queries() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("workspace-search.db");
        let engine = crate::state::shared_engine(Some(SearchEngine::fts_only(&db_path).unwrap()));

        let error = hybrid_code(
            &engine,
            &Arc::new(Mutex::new(SemanticRuntimeStatus::Disabled)),
            WorkspaceSearchMode::PostgresRemoteOverlay,
            Some(&ConfiguredBaselineStatus {
                backend: "postgres",
                selection: "branch main".to_owned(),
                issue: None,
                support: None,
            }),
            Some(retryable_postgres_source()),
            &IndexProgress::new(),
            "НесуществующееСлово",
            10,
            usize::MAX,
        )
        .unwrap_err();

        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR, "{}", error.message);
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("reasonCode"))
                .and_then(|value| value.as_str()),
            Some("refresh_retry_exhausted")
        );
    }

    #[test]
    fn promote_dotted_method_definitions_does_not_mark_different_line_end_as_both() {
        let a = code_hit("CommonModules/Rates/Ext/Module.bsl", "GetRate", "function");
        let mut b = a.clone();
        b.line_end += 1;
        let lex = [a];
        let sem = [code_hit("Other.bsl", "Other", "procedure"), b];
        let mut fused = bsl_search::fuse_smart(&lex, &sem, "Rates.GetRate", 1);

        super::promote_dotted_method_definitions("Rates.GetRate", &lex, &sem, &mut fused, 1);

        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].modality, Modality::Lexical);
    }
}
