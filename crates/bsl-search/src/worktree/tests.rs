use super::*;
use crate::embedder::payload_tests::{success, PayloadServer};
use crate::{EmbedderConfig, Store};
use std::cell::Cell;

fn embed(
    index: &Arc<WorktreeSearchIndex>,
    check: impl FnMut(&[FileKey]) -> Result<(), WorktreeVectorError>,
) -> Result<(), WorktreeVectorError> {
    WorktreeSearchIndex::embed_pending(&Arc::downgrade(index), check)
}

const SOURCE: &str = "Процедура ЛичныйМетод()\n Сообщить(\"путь\\синтетика\");\nКонецПроцедуры";
const OTHER: &str = "Процедура ИнойМетод()\nКонецПроцедуры";

fn prepare(
    session: &WorktreeSearchSession,
    config: &EmbedderConfig,
    previous: Option<&WorktreeSearchIndex>,
    source: &str,
) -> Arc<WorktreeSearchIndex> {
    session.prepare(
        [(FileKey::new("extension", "Ext/Module.bsl"), source)],
        Some(Embedder::new(config.clone())),
        previous,
    )
}

#[test]
fn worktree_baseline_verification_uses_the_profile_without_a_query_vector() {
    use sha2::{Digest, Sha256};
    let dir = stdx::test_temp::tempdir().unwrap();
    let path = dir.path().join("tokenizer.json");
    let artifact = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#;
    std::fs::write(&path, artifact).unwrap();
    let hash =
        Sha256::digest(artifact).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let policy = crate::TokenPolicy::load(&path, &hash, 16).unwrap();
    let embedder =
        Embedder::new(EmbedderConfig { token_policy: Some(policy), ..Default::default() });
    let key = FileKey::configuration("Module.bsl");
    let source = format!("{SOURCE}\n{}", "Сообщить(\"x\");\n".repeat(30));
    let (documents, _) =
        crate::document::prepare_indexed_documents(&key, &source, None, Some(&embedder)).unwrap();
    let fingerprint =
        crate::workspace_overlay::fingerprint_overlay_documents(&documents, &key.path);
    assert!(
        WorktreeBaselineFile::verify(&key, &source, &fingerprint, Some(&embedder)).is_some(),
        "the tokenized profile reproduces the published fingerprint"
    );
    assert!(
        WorktreeBaselineFile::verify(&key, &source, &fingerprint, None).is_none(),
        "plain chunking must not verify a tokenized baseline"
    );
}

#[test]
fn worktree_one_unpreparable_file_does_not_block_other_vectors() {
    use sha2::{Digest, Sha256};
    let dir = stdx::test_temp::tempdir().unwrap();
    let path = dir.path().join("tokenizer.json");
    let artifact = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#;
    std::fs::write(&path, artifact).unwrap();
    let hash =
        Sha256::digest(artifact).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let policy = crate::TokenPolicy::load(&path, &hash, 1000).unwrap();
    let server = PayloadServer::new(success);
    let mut config = server.config(512);
    config.token_policy = Some(policy);
    let session = WorktreeSearchSession::new(Some((10, 65536))).unwrap();
    let long_name = "A".repeat(600);
    let bad = format!("Procedure {long_name}()\nEndProcedure");
    let index = session.prepare(
        [
            (FileKey::new("extension", "Bad.bsl"), bad.as_str()),
            (FileKey::new("extension", "Good.bsl"), "Procedure P()\nEndProcedure"),
        ],
        Some(Embedder::new(config)),
        None,
    );
    assert_eq!(index.status().reason, Some(WorktreeVectorError::Pending));
    assert!(index.vector_reserve_bytes() > 0);
    embed(&index, |_| Ok(())).unwrap();
    assert_eq!(index.status().embedded, 1);
    assert_eq!(server.requests().len(), 1);
    assert!(matches!(index.status().reason, Some(WorktreeVectorError::Embedding(_))));
    assert_eq!(index.lexical_hits("P", 1).len(), 1);
}

#[test]
fn worktree_oversized_input_without_tokenizer_does_not_block_other_vectors() {
    let server = PayloadServer::new(success);
    let session = WorktreeSearchSession::new(Some((10, 65536))).unwrap();
    let long_name = "A".repeat(600);
    let bad = format!("Procedure {long_name}()\nEndProcedure");
    let index = session.prepare(
        [
            (FileKey::new("extension", "Bad.bsl"), bad.as_str()),
            (FileKey::new("extension", "Good.bsl"), "Procedure P()\nEndProcedure"),
        ],
        Some(Embedder::new(server.config(512))),
        None,
    );
    assert_eq!(index.status().reason, Some(WorktreeVectorError::Pending));
    embed(&index, |_| Ok(())).unwrap();
    assert_eq!(server.requests().len(), 1);
    assert_eq!(index.status().embedded, 1);
    assert!(matches!(index.status().reason, Some(WorktreeVectorError::Embedding(_))));
    assert_eq!(index.lexical_hits("P", 1).len(), 1);
}

#[test]
fn worktree_lexical_and_vector_permissions_are_connection_local() {
    let server = PayloadServer::new(success);
    let config = server.config(4096);
    assert!(WorktreeSearchSession::new(Some((0, 100))).is_err());
    assert!(WorktreeSearchSession::new(Some((1, 0))).is_err());
    let disabled = WorktreeSearchSession::new(None).unwrap();
    let index = prepare(&disabled, &config, None, SOURCE);
    assert_eq!(index.lexical_hits("лИчНыЙмЕтОд", 1)[0].score, 1.);
    assert_eq!(embed(&index, |_| Ok(())), Err(WorktreeVectorError::Disabled));
    assert_eq!(index.status().usage.bytes, 0);
    assert_eq!(index.vector_reserve_bytes(), 0);
    assert!(index.semantic_hits(&[1., 2., 3.], 10).is_empty());
    let active = WorktreeSearchSession::new(Some((2, 4096))).unwrap();
    let empty = active.prepare([], Some(Embedder::new(config.clone())), None);
    embed(&empty, |_| panic!("no work to authorize")).unwrap();
    let unconfigured = active.prepare([(FileKey::new("extension", "A.bsl"), SOURCE)], None, None);
    assert_eq!(unconfigured.status().reason, Some(WorktreeVectorError::ProviderUnavailable));
    assert_eq!(unconfigured.lexical_hits("ЛичныйМетод", 1).len(), 1);
    assert!(server.requests().is_empty());
    let paid = prepare(&active, &config, None, SOURCE);
    embed(&paid, |_| Ok(())).unwrap();
    let other = WorktreeSearchSession::new(Some((1, 4096))).unwrap();
    let foreign = prepare(&other, &config, Some(&paid), SOURCE);
    assert_eq!(foreign.status().embedded, 0);
    assert_eq!(foreign.status().usage.requests, 0);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn worktree_embedding_respects_the_configured_batch_size() {
    let server = PayloadServer::new(success);
    let config = server.config(4096);
    let session = WorktreeSearchSession::new(Some((2, 65536))).unwrap();
    let source = format!("{SOURCE}\n{OTHER}");
    let index = prepare(&session, &config, None, &source);
    assert_eq!(index.status().documents, 2);
    WorktreeSearchIndex::embed_pending_with_batch(&Arc::downgrade(&index), 1, |_| Ok(()))
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request).unwrap();
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
    }
    assert_eq!(index.status().embedded, 2);
}

#[test]
fn worktree_debits_final_json_on_every_attempt_and_accepts_exact_boundaries() {
    let server =
        PayloadServer::new(|i, body| if i == 0 { (503, "{}".into()) } else { success(i, body) });
    let mut config = server.config(4096);
    config.document_prefix = "документ\\\"\n".into();
    config.provider = Some("провайдер".into());
    let first = WorktreeSearchSession::new(Some((3, 16384))).unwrap();
    let index = prepare(&first, &config, None, SOURCE);
    assert!(matches!(embed(&index, |_| Ok(())), Err(WorktreeVectorError::Embedding(_))));
    assert_eq!(index.status().embedded, 0);
    let captured = server.requests();
    let len = captured[0].len() as u64;
    let decoded: serde_json::Value = serde_json::from_slice(&captured[0]).unwrap();
    assert!(decoded["input"][0].as_str().unwrap().starts_with(&config.document_prefix));
    assert_eq!(index.status().usage, WorktreeVectorUsage { requests: 1, bytes: len });
    embed(&index, |_| Ok(())).unwrap();
    assert_eq!(server.requests()[1], captured[0]);
    assert_eq!(index.status().usage, WorktreeVectorUsage { requests: 2, bytes: len * 2 });
    assert_eq!(index.status().embedded, index.status().documents);
    assert_eq!(index.semantic_hits(&[1., 2., 3.], 1)[0].symbol_name, "ЛичныйМетод");
    assert_eq!(server.requests().len(), 2);
    for budget in [(1, len), (1, len * 3), (3, len)] {
        let session = WorktreeSearchSession::new(Some(budget)).unwrap();
        let a = prepare(&session, &config, None, SOURCE);
        embed(&a, |_| Ok(())).unwrap();
        let b = prepare(&session, &config, None, SOURCE);
        assert_eq!(embed(&b, |_| Ok(())), Err(WorktreeVectorError::BudgetExhausted));
        assert_eq!(b.status().usage, WorktreeVectorUsage { requests: 1, bytes: len });
    }
    let too_small = WorktreeSearchSession::new(Some((10, len - 1))).unwrap();
    let b = prepare(&too_small, &config, None, SOURCE);
    assert_eq!(embed(&b, |_| Ok(())), Err(WorktreeVectorError::BudgetExhausted));
    assert_eq!(b.status().usage, WorktreeVectorUsage::default());
    assert_eq!(server.requests().len(), 5);
}

#[test]
fn worktree_reuses_only_current_payloads_and_profile_and_fences_late_replies() {
    let server = PayloadServer::new(success);
    let config = server.config(16384);
    let session = WorktreeSearchSession::new(Some((12, 100000))).unwrap();
    let source = format!("{SOURCE}\n{OTHER}");
    let first = prepare(&session, &config, None, &source);
    embed(&first, |_| Ok(())).unwrap();
    let changed = format!("{SOURCE}\n{}", OTHER.replace("ИнойМетод", "Изменённый"));
    let next = prepare(&session, &config, Some(&first), &changed);
    assert_eq!(next.status().documents, 2);
    assert_eq!(next.status().embedded, 1);
    embed(&next, |_| Ok(())).unwrap();
    let captured = server.requests();
    let request: serde_json::Value = serde_json::from_slice(&captured[1]).unwrap();
    assert_eq!(request["input"].as_array().unwrap().len(), 1);
    assert!(request["input"][0].as_str().unwrap().contains("Изменённый"));
    let reused = prepare(&session, &config, Some(&next), &changed);
    embed(&reused, |_| panic!("no paid input remains")).unwrap();
    assert_eq!(reused.status().embedded, 2);
    let mut changed_profile = config;
    changed_profile.provider = Some("other-provider".into());
    let index = prepare(&session, &changed_profile, Some(&next), &changed);
    assert_eq!(index.status().embedded, 0);
    assert_eq!(
        embed(&index, |_| Err(WorktreeVectorError::OwnerLost)),
        Err(WorktreeVectorError::OwnerLost)
    );
    assert_eq!(server.requests().len(), 2);
    let checks = Cell::new(0);
    assert_eq!(
        embed(&index, |_| {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                Ok(())
            } else {
                Err(WorktreeVectorError::Cancelled)
            }
        }),
        Err(WorktreeVectorError::Cancelled)
    );
    assert_eq!(index.status().embedded, 0);
    assert_eq!(index.status().reason, Some(WorktreeVectorError::Cancelled));
    assert_eq!(server.requests().len(), 3);
    assert_eq!(index.lexical_hits("Изменённый", 1).len(), 1);
}

#[test]
fn worktree_publication_retries_paid_batch_and_checks_each_split() {
    let server = PayloadServer::new(success);
    let config = server.config(4096);
    let session = WorktreeSearchSession::new(Some((10, 10000))).unwrap();
    let index = session.prepare(
        [(FileKey::new("extension", "A.bsl"), SOURCE), (FileKey::new("extension", "B.bsl"), OTHER)],
        Some(Embedder::new(config.clone())),
        None,
    );
    let keys: Vec<_> = index.vectors.lock().unwrap().keys().cloned().collect();
    let embedder = Embedder::new(config.clone());
    let largest = keys.iter().map(|k| embedder.prepare_request(&[k]).unwrap().len()).max().unwrap();
    let mut smaller = config;
    smaller.max_request_bytes = largest;
    let index = session.prepare(
        [(FileKey::new("extension", "A.bsl"), SOURCE), (FileKey::new("extension", "B.bsl"), OTHER)],
        Some(Embedder::new(smaller)),
        None,
    );
    let checks = Cell::new(0);
    let result = embed(&index, |sources| {
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].root_id, "extension");
        checks.set(checks.get() + 1);
        match checks.get() {
            2 => Err(WorktreeVectorError::Busy),
            4 => Err(WorktreeVectorError::OwnerLost),
            _ => Ok(()),
        }
    });
    assert_eq!(result, Err(WorktreeVectorError::OwnerLost));
    assert_eq!(server.requests().len(), 1);
    assert_eq!(index.status().embedded, 1);
    embed(&index, |_| Ok(())).unwrap();
    assert_eq!(index.status().embedded, 2);
    assert_eq!(server.requests().len(), 2);
    assert_eq!(
        index.status().usage.bytes,
        server.requests().iter().map(|r| r.len() as u64).sum::<u64>()
    );
}

#[test]
fn worktree_readonly_sqlite_shortlist_hides_replaced_roots_before_limit() {
    let mut store = Store::in_memory().unwrap();
    for (root, hash) in [("one", b"old"), ("two", b"new")] {
        store.reindex_file(root, "Module.bsl", hash, &Chunker::chunk(SOURCE), None).unwrap();
    }
    let result = store
        .worktree_lexical_hits("ЛичныйМетод", 1, 10, |key, hash| {
            key.root_id == "two" && hash == b"new"
        })
        .unwrap();
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].root_id, "two");
    let empty = store.worktree_lexical_hits("ЛичныйМетод", 1, 1, |_, _| false).unwrap();
    assert!(empty.hits.is_empty());
    assert!(empty.truncated);
    assert_eq!(store.text_search("ЛичныйМетод", 10, Some("code")).unwrap().len(), 2);
}

#[test]
fn worktree_native_id_never_supplies_a_stale_score_or_graph_context() {
    let mut store = Store::in_memory().unwrap();
    let embedder = Embedder::new(EmbedderConfig {
        model: "fixture".into(),
        dim: Some(3),
        ..Default::default()
    });
    store.reindex_file("ext", "A.bsl", b"saved", &Chunker::chunk(SOURCE), None).unwrap();
    let id = store.text_search("ЛичныйМетод", 1, Some("code")).unwrap()[0].chunk_id;
    store
        .set_chunk_embeddings_with_identity(&[(id, vec![0., 1., 0.])], Some(("fixture", 3)))
        .unwrap();
    let native = crate::VectorIndex::build(3, &[(id, vec![1., 0., 0.])]).unwrap();
    let query = [1., 0., 0.];
    let search = || {
        store
            .worktree_persisted_hits(
                WorktreeQuery::Semantic(&query),
                Some((&embedder, &native)),
                1,
                8,
                |_, h| h == b"saved",
            )
            .unwrap()
    };
    let result = search();
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].score, 0.);
    store.set_chunk_graph_context(id, Some("foreign edge")).unwrap();
    let hidden = search();
    assert!(hidden.hits.is_empty());
    assert!(hidden.truncated);
}

#[test]
fn worktree_readers_and_next_generation_progress_while_a_document_is_in_flight() {
    let (arrive, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let server = PayloadServer::new(move |i, b| {
        arrive.send(()).unwrap();
        resume.recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(2))).unwrap();
        success(i, b)
    });
    let config = server.config(4096);
    let session = WorktreeSearchSession::new(Some((3, 20000))).unwrap();
    let index = prepare(&session, &config, None, SOURCE);
    let weak = Arc::downgrade(&index);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| WorktreeSearchIndex::embed_pending(&weak, |_| Ok(())));
        entered.recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(2))).unwrap();
        assert_eq!(index.status().usage.requests, 1);
        assert_eq!(index.lexical_hits("ЛичныйМетод", 1).len(), 1);
        let fresh = prepare(&session, &config, Some(&index), OTHER);
        assert_eq!(embed(&fresh, |_| Ok(())), Err(WorktreeVectorError::Busy));
        assert!(fresh.lexical_hits("ЛичныйМетод", 1).is_empty());
        drop(index);
        assert!(weak.upgrade().is_none(), "blocked HTTP must release the old generation");
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Err(WorktreeVectorError::Cancelled));
        assert_eq!(fresh.status().embedded, 0);
    });
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn worktree_provider_deadline_preserves_paid_attempt_and_local_search() {
    let (release, resume) = std::sync::mpsc::channel();
    let server = PayloadServer::new(move |i, b| {
        let _ = resume.recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(5)));
        success(i, b)
    });
    let config = server.config(4096);
    let session =
        WorktreeSearchSession::with_request_timeout(Some((1, 4096)), Duration::from_secs(1))
            .unwrap();
    let index = prepare(&session, &config, None, SOURCE);
    let result = embed(&index, |_| Ok(()));
    release.send(()).unwrap();
    assert!(
        matches!(
            result,
            Err(WorktreeVectorError::Embedding(EmbeddingFailure {
                code: EmbeddingFailureCode::EmbeddingTimeout,
                ..
            }))
        ),
        "{result:?}"
    );
    assert_eq!(index.status().usage.requests, 1);
    assert_eq!(index.status().embedded, 0);
    assert_eq!(embed(&index, |_| Ok(())), Err(WorktreeVectorError::BudgetExhausted));
    assert_eq!(index.lexical_hits("ЛичныйМетод", 1).len(), 1);
}

#[test]
fn worktree_external_candidate_requires_matching_manifest_snapshot_and_whole_file() {
    let store = Store::in_memory().unwrap();
    let key = FileKey::configuration("Module.bsl");
    let fingerprint = crate::workspace_overlay::fingerprint_content(SOURCE, &key.path);
    let snap = crate::Snapshot::new("one", crate::CorpusId::WorkspaceCode).with_fingerprint("f1");
    store
        .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
            snapshot_id: "one".into(),
            snapshot_fingerprint: Some("f1".into()),
            files: vec![crate::BaselineManifestFile {
                collection: "code".into(),
                root_id: key.root_id.clone(),
                path: key.path.clone(),
                file_fingerprint: fingerprint.clone(),
                document_count: 1,
                file_object_id: "o1".into(),
            }],
        })
        .unwrap();
    let selected = std::collections::HashSet::from([key.clone()]);
    assert_eq!(store.worktree_manifest_fingerprints(&snap, &selected).unwrap()[&key], fingerprint);
    assert!(store
        .worktree_manifest_fingerprints(&snap.with_fingerprint("f2"), &selected)
        .unwrap()
        .is_empty());
    assert!(WorktreeBaselineFile::verify(&key, &format!("{SOURCE}\n{OTHER}"), &fingerprint, None)
        .is_none());
    let file = WorktreeBaselineFile::verify(&key, SOURCE, &fingerprint, None).unwrap();
    let mut hit = SearchHit::from_document(&file.0[0], 0.5);
    assert_eq!(file.qualify(&hit).unwrap().text, hit.text);
    hit.text = "stale".into();
    assert!(file.qualify(&hit).is_none());
    hit.text.clear();
    hit.root_id = "other".into();
    assert!(file.qualify(&hit).is_none());
}

#[test]
fn worktree_shared_and_session_scores_use_one_question_without_charging_documents_twice() {
    let server = PayloadServer::new(success);
    let mut config = server.config(8192);
    config.document_prefix = "document: ".into();
    config.query_prefix = "question: ".into();
    let embedder = Embedder::new(config.clone());
    let mut store = Store::in_memory().unwrap();
    store.reindex_file("main", "Module.bsl", b"main", &Chunker::chunk(OTHER), None).unwrap();
    let id = store.text_search("ИнойМетод", 1, Some("code")).unwrap()[0].chunk_id;
    let shared_vector = vec![1., 1., 1.];
    store
        .set_chunk_embeddings_with_identity(
            &[(id, shared_vector.clone())],
            Some((embedder.storage_identity(), 3)),
        )
        .unwrap();
    let shared = crate::VectorIndex::build(3, &[(id, shared_vector)]).unwrap();
    let session = WorktreeSearchSession::new(Some((3, 8192))).unwrap();
    let private = prepare(&session, &config, None, SOURCE);
    embed(&private, |_| Ok(())).unwrap();
    let question = embedder.embed("example").unwrap();
    let common = store
        .worktree_persisted_hits(
            WorktreeQuery::Semantic(&question),
            Some((&embedder, &shared)),
            1,
            10,
            |_, h| h == b"main",
        )
        .unwrap();
    assert_eq!(common.hits[0].symbol_name, "ИнойМетод");
    assert_eq!(private.semantic_hits(&question, 1)[0].symbol_name, "ЛичныйМетод");
    let received = server.requests();
    assert_eq!(received.len(), 2);
    let last: serde_json::Value = serde_json::from_slice(&received[1]).unwrap();
    assert_eq!(last["input"][0], "question: example");
    assert_eq!(
        private.status().usage,
        WorktreeVectorUsage { requests: 1, bytes: received[0].len() as u64 }
    );
    assert!(store.text_search("ЛичныйМетод", 10, Some("code")).unwrap().is_empty());
    assert_eq!(store.embedding_count_by_collection("code").unwrap(), 1);
}

#[test]
fn worktree_prepare_cancel_and_memory_admission_keep_lexical_search_available() {
    let server = PayloadServer::new(success);
    let config = server.config(8192);
    let session = WorktreeSearchSession::new(Some((2, 8192))).unwrap();
    let mut checkpoints = 0;
    let cancelled = session.prepare_cancellable(
        [(FileKey::configuration("Module.bsl"), SOURCE)],
        Some(Embedder::new(config.clone())),
        None,
        || {
            checkpoints += 1;
            checkpoints > 1
        },
    );
    assert!(matches!(cancelled, Err(WorktreeVectorError::Cancelled)));
    let plan = prepare(&session, &config, None, SOURCE);
    assert!(plan.estimated_bytes() >= SOURCE.len());
    assert!(plan.vector_reserve_bytes() > config.dim.unwrap() * 4);
    plan.defer_for_memory();
    assert_eq!(plan.status().reason, Some(WorktreeVectorError::MemoryLimit));
    assert_eq!(plan.lexical_hits("ЛичныйМетод", 1)[0].symbol_name, "ЛичныйМетод");
    assert!(server.requests().is_empty());
    embed(&plan, |_| Ok(())).unwrap();
    assert_eq!(plan.status().reason, None);
    assert_eq!(plan.vector_reserve_bytes(), 0);
}
