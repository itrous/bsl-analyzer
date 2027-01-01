use super::*;
use crate::{cache::WorkspaceCacheLayout, McpProfile, McpServer};
use bsl_search::{IndexPassState, SearchEngine};
use rmcp::handler::server::wrapper::Parameters;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

fn targets(state: &SharedState) -> Value {
    serde_json::to_value(state.workspace_indexing()).unwrap()["targets"].clone()
}

#[test]
fn indexing_owner_lifecycles_reference() {
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    for (lifecycle, expected) in [
        (ReferenceSearchLifecycle::Uninitialized, "waiting"),
        (ReferenceSearchLifecycle::Loading, "running"),
        (ReferenceSearchLifecycle::Ready, "ready"),
        (
            ReferenceSearchLifecycle::Failed {
                message: "private path/token must not escape".into(),
                reason_code: "arbitrary".into(),
            },
            "failed",
        ),
    ] {
        *state.reference_search.lifecycle.lock().unwrap() = lifecycle;
        let wire = serde_json::to_value(state.reference_indexing()).unwrap();
        let target = &wire["targets"][0];
        assert_eq!(target["state"], expected);
        for field in ["phase", "progress", "pass_id"] {
            assert!(target[field].is_null());
        }
        assert!(!wire.to_string().contains("private"));
    }
    let held = state.reference_search.lifecycle.lock().unwrap();
    assert_eq!(
        serde_json::to_value(state.reference_indexing()).unwrap()["targets"][0]["state"],
        "unknown"
    );
    drop(held);
    state.reference_search.stopped.store(true, Ordering::Release);
    assert_eq!(
        serde_json::to_value(state.reference_indexing()).unwrap()["targets"][0]["state"],
        "cancelled"
    );
}

#[test]
fn indexing_local_qualification_projection() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.search_engine.lock().unwrap() =
        Some(SearchEngine::fts_only(&dir.path().join("search.db")).unwrap());
    assert_eq!(targets(&state)[0]["state"], "ready");
    assert_eq!(targets(&state)[1]["state"], "disabled");
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    assert_eq!(targets(&state)[1]["reason_code"], "pending_work");
    state.search_engine.lock().unwrap().as_mut().unwrap().set_workspace_root(dir.path());
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .initialize_workspace_overlay_clean()
        .unwrap();
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    assert_eq!(targets(&state)[1]["reason_code"], "identity_unverified");
    let mut pass = state.index_progress.begin_pass();
    pass.token().set_totals(1, 5, 1);
    pass.token().advance(3, 0);
    let id = targets(&state)[1]["pass_id"].clone();
    assert_eq!(targets(&state)[1]["state"], "running");
    assert_eq!(targets(&state)[1]["progress"]["completed"], 3);
    pass.finish(IndexPassState::Failed);
    assert_eq!(targets(&state)[1]["state"], "failed");
    assert_eq!(targets(&state)[1]["pass_id"], id);
    assert!(targets(&state)[1]["progress"].is_null());
    let mut next = state.index_progress.begin_pass();
    next.finish(IndexPassState::Superseded);
    assert_eq!(targets(&state)[1]["state"], "superseded");
    assert_ne!(targets(&state)[1]["pass_id"], id);
    let mut ready = state.index_progress.begin_pass();
    ready.finish(IndexPassState::Ready);
    let ready_id = targets(&state)[1]["pass_id"].clone();
    let held = state.search_engine.lock().unwrap();
    assert_eq!(targets(&state)[1]["state"], "unknown");
    assert_eq!(
        targets(&state)[1]["pass_id"],
        ready_id,
        "engine contention cannot erase a known attempt"
    );
    drop(held);
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::EmbeddingFailed(
        bsl_search::EmbeddingFailure::new(bsl_search::EmbeddingFailureCode::EmbeddingTimeout),
    );
    assert_eq!(targets(&state)[1]["state"], "failed", "a typed embedding failure is a failure");
    assert_eq!(targets(&state)[1]["reason_code"], "native_failure");
}

/// Parallel calls meet a busy engine all the time, and "unknown" next to hits from that very
/// index contradicts itself.
#[test]
fn a_running_search_does_not_hide_that_the_index_is_ready() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.search_engine.lock().unwrap() =
        Some(SearchEngine::fts_only(&dir.path().join("search.db")).unwrap());
    let free = targets(&state);
    assert_eq!(free[0]["state"], "ready");
    assert_eq!(free[1]["state"], "disabled");

    let mut held = state.search_engine.lock().unwrap();
    assert_eq!(targets(&state), free);
    *held = None;
    drop(held);

    let _held = state.search_engine.lock().unwrap();
    assert_eq!(targets(&state)[0]["state"], "waiting", "an empty slot is not a ready index");
}

#[test]
fn running_semantic_pass_progress_survives_contended_engine_and_runtime() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.search_engine.lock().unwrap() =
        Some(SearchEngine::fts_only(&dir.path().join("search.db")).unwrap());
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Indexing;
    let pass = state.index_progress.begin_pass();
    pass.token().set_totals(1, 5, 1);
    pass.token().advance(3, 0);

    let _engine = state.search_engine.lock().unwrap();
    let _runtime = state.semantic_runtime.lock().unwrap();
    let observed = targets(&state);
    assert_eq!(observed[0]["state"], "ready", "{observed}");
    assert_eq!(observed[1]["state"], "running", "{observed}");
    assert_eq!(observed[1]["progress"]["completed"], 3, "{observed}");

    // Lease supersession must still override the active pass even while `semantic_runtime` is held.
    state.workspace_lease.supersede_for_test();
    let superseded = targets(&state);
    assert_eq!(superseded[1]["state"], "superseded", "{superseded}");
}

#[tokio::test]
async fn indexing_workspace_responses() {
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Indexing;
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    for action in ["status", "search_code"] {
        let params = if action == "status" {
            json!({"action": action})
        } else {
            json!({"action": action, "query": "needle"})
        };
        let response = server
            .workspace_search(
                Parameters(serde_json::from_value(params).unwrap()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let body = response.structured_content.unwrap();
        assert_eq!(body["indexing"]["targets"][0]["kind"], "lexical");
        assert_eq!(body["indexing"]["targets"][1]["kind"], "semantic");
        assert_eq!(body["indexing"]["targets"].as_array().unwrap().len(), 2);
    }
    let dir = stdx::test_temp::tempdir().unwrap();
    *state.search_engine.lock().unwrap() =
        Some(SearchEngine::fts_only(&dir.path().join("search.db")).unwrap());
    let mut pass = state.index_progress.begin_pass();
    pass.token().set_totals(1, 10, 1);
    pass.token().advance(4, 0);
    let response = server
        .workspace_search(
            Parameters(
                serde_json::from_value(json!({"action":"search_code","query":"needle"})).unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let body = response.structured_content.unwrap();
    assert_eq!(body["indexing"]["targets"][0]["state"], "ready");
    assert_eq!(body["indexing"]["targets"][1]["state"], "running");
    assert_eq!(body["indexing"]["targets"][1]["progress"]["completed"], 4);
    pass.finish(IndexPassState::Ready);
    let error = server
        .workspace_search(
            Parameters(
                serde_json::from_value(
                    json!({"action":"search_code","query":"needle","max_output_tokens":0}),
                )
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message, "budget_too_small");
    let listed = server
        .workspace_search(
            Parameters(
                serde_json::from_value(
                    json!({"action":"list_platform","name":"NoSuchPlatformName"}),
                )
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(listed.structured_content.unwrap().get("indexing").is_none());
}

#[tokio::test]
async fn indexing_reference_responses() {
    let dir = stdx::test_temp::tempdir().unwrap();
    for profile in [McpProfile::Workspace, McpProfile::Reference] {
        let mut state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        *state.reference_search.lifecycle.lock().unwrap() = ReferenceSearchLifecycle::Loading;
        state.search_engine = state.reference_search.engine.clone();
        let server = McpServer::new(profile, state.clone());
        for ready in [false, true] {
            if ready {
                *state.reference_search.engine.lock().unwrap() = Some(
                    SearchEngine::fts_only(&dir.path().join(format!("{}.db", profile.as_str())))
                        .unwrap(),
                );
                *state.reference_search.lifecycle.lock().unwrap() = ReferenceSearchLifecycle::Ready;
            }
            for action in ["find_docs", "search_docs", "status"] {
                if profile == McpProfile::Workspace && action == "status" {
                    continue;
                }
                let params = if action == "status" {
                    json!({"action": action})
                } else {
                    json!({"action": action, "query": "missing"})
                };
                let result = if profile == McpProfile::Workspace {
                    server
                        .workspace_search(
                            Parameters(serde_json::from_value(params).unwrap()),
                            CancellationToken::new(),
                        )
                        .await
                } else {
                    server
                        .reference_search(
                            Parameters(serde_json::from_value(params).unwrap()),
                            CancellationToken::new(),
                        )
                        .await
                };
                if ready && action == "search_docs" {
                    assert!(result.is_err(), "no semantic provider remains a hard error");
                    continue;
                }
                let body = result.unwrap().structured_content.unwrap();
                let targets = body["indexing"]["targets"].as_array().unwrap();
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0]["kind"], "reference");
                assert_eq!(targets[0]["state"], if ready { "ready" } else { "running" });
            }
        }
    }
}

async fn dispatch(server: &McpServer, profile: McpProfile, action: &str, query: &str) -> Value {
    let params = if action == "status" {
        json!({"action": action})
    } else {
        json!({"action": action, "query": query})
    };
    let response = if profile == McpProfile::Workspace {
        server
            .workspace_search(
                Parameters(serde_json::from_value(params).unwrap()),
                CancellationToken::new(),
            )
            .await
    } else {
        server
            .reference_search(
                Parameters(serde_json::from_value(params).unwrap()),
                CancellationToken::new(),
            )
            .await
    }
    .unwrap();
    let body = response.structured_content.expect("dispatcher publishes structured response");
    let tool = McpServer::profile_router(profile)
        .list_all()
        .into_iter()
        .find(|tool| tool.name == "search")
        .unwrap();
    let schema = Value::Object(tool.output_schema.unwrap().as_ref().clone());
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&body), "actual dispatcher output must match tools/list: {body}");
    let mut missing = body.clone();
    missing.as_object_mut().unwrap().remove("indexing");
    assert!(!validator.is_valid(&missing), "covered response cannot bypass indexing");
    body
}

fn assert_scope(body: &Value, expected: &[&str]) {
    let indexing = &body["indexing"];
    assert_eq!(indexing["schema_version"], "1");
    let targets = indexing["targets"].as_array().unwrap();
    assert_eq!(targets.len(), expected.len());
    for (target, kind) in targets.iter().zip(expected) {
        assert_eq!(target["kind"], *kind);
        for key in ["kind", "state", "phase", "progress", "pass_id", "reason_code"] {
            assert!(target.get(key).is_some(), "missing {key}: {body}");
        }
        assert_eq!(target.as_object().unwrap().len(), 6);
    }
}

#[tokio::test]
async fn indexing_workspace_dispatch_warming_and_degraded_hits_and_empty() {
    let mut warming = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    warming.workspace_search_mode = WorkspaceSearchMode::PostgresRemoteOverlay;
    warming.baseline = crate::baseline::DeferredBaselineRuntime::pending_for_test();
    let server = McpServer::new(McpProfile::Workspace, warming);
    let body = dispatch(&server, McpProfile::Workspace, "search_code", "needle").await;
    assert_eq!(body["status"], "not_ready");
    assert!(body["detail"].as_str().unwrap().contains("PostgreSQL"));
    assert_scope(&body, &["lexical", "semantic"]);

    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
    engine.index_directory_fts(dir.path()).unwrap();
    engine.set_workspace_root(dir.path());
    engine.initialize_workspace_overlay_clean().unwrap();
    *state.search_engine.lock().unwrap() = Some(engine);
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    for runtime in [
        SemanticRuntimeStatus::Indexing,
        SemanticRuntimeStatus::Failed("fixture failure".into()),
        SemanticRuntimeStatus::Disabled,
    ] {
        *state.semantic_runtime.lock().unwrap() = runtime;
        for (query, expected_hits) in [("Needle", true), ("AbsentTerm", false)] {
            let body = dispatch(&server, McpProfile::Workspace, "search_code", query).await;
            assert_scope(&body, &["lexical", "semantic"]);
            assert_eq!(
                !body["hits"]
                    .as_array()
                    .unwrap_or_else(|| panic!("missing hits: {body}"))
                    .is_empty(),
                expected_hits,
                "{body}"
            );
            assert!(body["degraded"].is_string(), "fallback preserves degradation: {body}");
        }
    }
    let mut pass = state.index_progress.begin_pass();
    pass.finish(IndexPassState::Superseded);
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    let body = dispatch(&server, McpProfile::Workspace, "search_code", "Needle").await;
    assert_scope(&body, &["lexical", "semantic"]);
    assert_eq!(body["indexing"]["targets"][1]["state"], "superseded");
}

/// A line of embedded data used to take its hit out of the answer: `total: 1` beside an empty
/// list, with no path to open.
#[tokio::test]
async fn search_code_keeps_a_hit_whose_line_outweighs_the_budget() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let data = "A".repeat(14_000);
    std::fs::write(
        dir.path().join("Module.bsl"),
        format!(
            "\nФункция Картинка()\n\tВозврат \"{data}\" + КодКартинки + \"{data}\";\nКонецФункции"
        ),
    )
    .unwrap();
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
    engine.index_directory_fts(dir.path()).unwrap();
    engine.set_workspace_root(dir.path());
    engine.initialize_workspace_overlay_clean().unwrap();
    *state.search_engine.lock().unwrap() = Some(engine);
    let server = McpServer::new(McpProfile::Workspace, state);

    let body = dispatch(&server, McpProfile::Workspace, "search_code", "кодкартинки").await;

    assert_eq!((&body["shown"], &body["total"]), (&json!(1), &json!(1)), "{body}");
    let hit = &body["hits"][0];
    assert_eq!(hit["path"], "Module.bsl");
    assert_eq!(hit["line_start"], 2);
    let snippet: Vec<_> = hit["snippet"].as_str().unwrap().lines().collect();
    assert_eq!(snippet[0], "Функция Картинка()", "a line that fits stays whole");
    let long = snippet[1];
    assert!(long.contains("A\" + КодКартинки + \"A"), "the window stands at the match: {long}");
    assert!(long.starts_with('…') && long.ends_with('…'), "both cuts are marked: {long}");
    assert_eq!(long.chars().count(), 202);
    assert_eq!(hit["snippet_truncated"], true, "{hit}");
    assert_eq!(body["budget_exhausted"], true, "a wider budget would show more");
}

fn reference_actor(
    hit: bool,
    fallback: bool,
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> Arc<crate::baseline::ExternalBaselineService> {
    use crate::baseline::{
        BaselineRequestKind, BaselineSnapshotDocuments, ExternalBaselineService,
    };
    use bsl_search::{BaselineRef, CorpusId, IndexedDocument, LexicalHit, SemanticHit, Snapshot};
    ExternalBaselineService::with_worker_for_test(move |kind| {
        match kind {
            BaselineRequestKind::ResolveSnapshot { reply } => {
                let _ = reply.send(Ok(Some((
                    BaselineRef::for_snapshot(CorpusId::Reference, "reference-fixture"),
                    Snapshot::new("reference-fixture", CorpusId::Reference),
                ))));
            }
            BaselineRequestKind::LexicalSearch { reply, .. }
            | BaselineRequestKind::FindCodeDefinitions { reply, .. } => {
                calls.fetch_or(1, Ordering::SeqCst);
                let answer = if fallback {
                    Err(bsl_search::SearchError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "fixture direct-search failure",
                    )))
                } else {
                    Ok(if hit {
                        vec![LexicalHit {
                            source_span: None,
                            collection: "platform".into(),
                            root_id: "".into(),
                            path: "platform://fixture".into(),
                            symbol_name: "Needle".into(),
                            kind: "method".into(),
                            line_start: 1,
                            line_end: 1,
                            text: "Needle documentation".into(),
                            rank: 1.0,
                        }]
                    } else {
                        vec![]
                    })
                };
                let _ = reply.send(answer);
            }
            BaselineRequestKind::SemanticSearch { reply, .. } => {
                calls.fetch_or(2, Ordering::SeqCst);
                let answer = if fallback {
                    Err(bsl_search::SearchError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "fixture direct-search failure",
                    )))
                } else {
                    Ok(if hit {
                        vec![SemanticHit {
                            source_span: None,
                            collection: "platform".into(),
                            root_id: "".into(),
                            path: "platform://fixture".into(),
                            symbol_name: "Needle".into(),
                            kind: "method".into(),
                            line_start: 1,
                            line_end: 1,
                            score: 1.0,
                        }]
                    } else {
                        vec![]
                    })
                };
                let _ = reply.send(answer);
            }
            BaselineRequestKind::LoadReferenceSnapshotDocuments { reply, .. } => {
                calls.fetch_or(4, Ordering::SeqCst);
                let documents = if hit {
                    vec![IndexedDocument {
                        collection: "platform".into(),
                        root_id: "".into(),
                        path: "platform://fixture".into(),
                        symbol_name: "Needle".into(),
                        kind: "method".into(),
                        line_start: 1,
                        line_end: 1,
                        text: "Needle documentation".into(),
                        content_hash: "fixture".into(),
                        graph_context: None,
                        source_span: None,
                    }]
                } else {
                    vec![]
                };
                let _ = reply.send(Ok(Some(BaselineSnapshotDocuments {
                    snapshot_id: "reference-fixture".into(),
                    fingerprint: None,
                    documents,
                    shared_embeddings: Default::default(),
                })));
            }
            BaselineRequestKind::EmbeddingIdentity { reply } => {
                let _ = reply.send(Ok(Some(("test-model".into(), 3))));
            }
            BaselineRequestKind::LoadBaselineManifest { reply, .. } => {
                let _ = reply
                    .send(Err(bsl_search::SearchError::Index("unused fixture request".into())));
            }
            BaselineRequestKind::Shutdown { reply } => {
                let _ = reply.send(());
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    })
}

#[tokio::test]
async fn indexing_reference_dispatch_profiles_local_remote_fallback_hits_and_empty() {
    use crate::baseline::{BaselineRuntime, ConfiguredBaselineStatus, DeferredBaselineRuntime};
    let dir = stdx::test_temp::tempdir().unwrap();
    let url = super::test_support::spawn_mock_embedding_server(vec![1.0, 0.0, 0.0]);
    for profile in [McpProfile::Workspace, McpProfile::Reference] {
        for mode in ["local", "remote", "fallback"] {
            for hit in [false, true] {
                let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
                let path = dir.path().join(format!("{}-{mode}-{hit}.db", profile.as_str()));
                let mut engine =
                    SearchEngine::new(&path, super::test_support::mock_semantic_config(&url))
                        .unwrap();
                if hit {
                    engine
                        .index_documents(
                            "platform",
                            "platform://fixture",
                            b"fixture",
                            &[bsl_search::Document {
                                title: "Needle".into(),
                                body: "Needle documentation".into(),
                                kind: "method".into(),
                            }],
                            None,
                        )
                        .unwrap();
                }
                *state.reference_search.engine.lock().unwrap() = Some(engine);
                *state.reference_search.lifecycle.lock().unwrap() = ReferenceSearchLifecycle::Ready;
                let mut state = state;
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                if mode != "local" {
                    state.reference_search.baseline =
                        DeferredBaselineRuntime::ready(BaselineRuntime {
                            configured_baseline: ConfiguredBaselineStatus {
                                backend: "postgres",
                                selection: "fixture".into(),
                                issue: None,
                                support: None,
                            },
                            external_baseline: Some(reference_actor(
                                hit,
                                mode == "fallback",
                                Arc::clone(&calls),
                            )),
                        });
                }
                if profile == McpProfile::Reference {
                    // Mirror SharedState's production reference-profile constructor aliases.
                    state.search_engine = Arc::clone(&state.reference_search.engine);
                    state.baseline = state.reference_search.baseline.clone();
                    state.index_progress = Arc::clone(&state.reference_search.progress);
                    state.semantic_runtime = Arc::clone(&state.reference_search.semantic_runtime);
                }
                let server = McpServer::new(profile, state);
                for action in ["find_docs", "search_docs"] {
                    let body = dispatch(&server, profile, action, "Needle").await;
                    assert_scope(&body, &["reference"]);
                    assert_eq!(body["indexing"]["targets"][0]["state"], "ready");
                    assert_eq!(
                        !body["hits"]
                            .as_array()
                            .unwrap_or_else(|| panic!("missing hits: {body}"))
                            .is_empty(),
                        hit,
                        "{mode}/{action}: {body}"
                    );
                }
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    match mode {
                        "local" => 0,
                        "remote" => 3,
                        _ => 7,
                    },
                    "the requested serving branch must actually execute"
                );
            }
        }
    }
}

#[tokio::test]
async fn indexing_workspace_dispatch_qualified_semantic_hits_and_empty() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let url = super::test_support::spawn_mock_embedding_server(vec![1.0, 0.0, 0.0]);
    for populated in [false, true] {
        let root = dir.path().join(format!("workspace-{populated}"));
        std::fs::create_dir(&root).unwrap();
        if populated {
            std::fs::write(root.join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
        }
        let mut engine = SearchEngine::new(
            &root.join("search.db"),
            super::test_support::mock_semantic_config(&url),
        )
        .unwrap();
        engine.index_directory(&root, None).unwrap();
        engine.set_workspace_root(&root);
        engine.initialize_workspace_overlay_clean().unwrap();
        engine.observe_semantic_boot_coverage(
            engine.chunk_count().ok(),
            engine.embedding_count_by_collection("code").ok(),
        );
        let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        *state.search_engine.lock().unwrap() = Some(engine);
        *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
        let server = McpServer::new(McpProfile::Workspace, state);
        for action in ["search_code", "status"] {
            let body = dispatch(&server, McpProfile::Workspace, action, "Needle").await;
            assert_scope(&body, &["lexical", "semantic"]);
            assert_eq!(body["indexing"]["targets"][1]["state"], "ready", "{body}");
            if action == "search_code" {
                assert_eq!(!body["hits"].as_array().unwrap().is_empty(), populated);
                assert!(body.get("degraded").is_none() || body["degraded"].is_null());
            }
        }
    }
}

#[test]
fn indexing_remote_qualification_combines_publication_and_overlay() {
    use crate::baseline::{
        BaselineRuntime, BaselineSemanticDetails, ConfiguredBaselineStatus,
        DeferredBaselineRuntime, ExternalBaselineState, ExternalBaselineStatus,
    };
    let dir = stdx::test_temp::tempdir().unwrap();
    let mut engine = SearchEngine::new(
        &dir.path().join("search.db"),
        super::test_support::mock_semantic_config("http://127.0.0.1:0"),
    )
    .unwrap();
    engine.set_workspace_root(dir.path());
    engine.set_serves_external_baseline(true).unwrap();
    engine
        .store()
        .save_baseline_manifest(&bsl_search::WorkspaceBaselineManifest {
            snapshot_id: "qualified".into(),
            snapshot_fingerprint: Some("fingerprint".into()),
            files: vec![],
        })
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let baseline = reference_actor(false, false, Arc::clone(&calls));
    let mut state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    state.workspace_search_mode = WorkspaceSearchMode::PostgresRemoteOverlay;
    *state.search_engine.lock().unwrap() = Some(engine);
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    state.baseline = DeferredBaselineRuntime::ready(BaselineRuntime {
        configured_baseline: ConfiguredBaselineStatus {
            backend: "postgres",
            selection: "fixture".into(),
            issue: None,
            support: None,
        },
        external_baseline: Some(Arc::clone(&baseline)),
    });
    let qualified = ExternalBaselineStatus {
        backend: "postgres",
        schema: "fixture".into(),
        selection: "fixture".into(),
        resolved: Some("qualified".into()),
        state: ExternalBaselineState::Ready {
            snapshot_id: "qualified".into(),
            fingerprint: Some("fingerprint".into()),
            documents: 0,
            files: 0,
        },
        semantic_details: Some(BaselineSemanticDetails {
            snapshot_id: "qualified".into(),
            fingerprint: Some("fingerprint".into()),
            publication: Some(bsl_search::BaselineSemanticPublication {
                model_id: "test-model".into(),
                dimension: 3,
                complete: true,
            }),
        }),
    };
    baseline.seed_status_cache_for_test(qualified.clone(), std::time::Duration::ZERO);
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::NoLocalDiffs;
    assert_eq!(
        targets(&state)[1]["reason_code"],
        "overlay_pending",
        "warmup verdict alone cannot initialize overlay evidence"
    );
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .initialize_workspace_overlay_clean()
        .unwrap();

    for warmup in [
        OverlayWarmupState::NoLocalDiffs,
        OverlayWarmupState::Synced { overlay_files: 0, embedded: 0 },
    ] {
        *state.overlay_warmup.lock().unwrap() = warmup;
        assert_eq!(
            targets(&state)[1]["state"],
            "ready",
            "publisher-qualified empty baseline is valid"
        );
    }
    for (snapshot_id, fingerprint) in [("next", "fingerprint"), ("next", "changed")] {
        let mut changed = qualified.clone();
        if let ExternalBaselineState::Ready { snapshot_id: id, fingerprint: fp, .. } =
            &mut changed.state
        {
            *id = snapshot_id.into();
            *fp = Some(fingerprint.into());
        }
        let details = changed.semantic_details.as_mut().unwrap();
        details.snapshot_id = snapshot_id.into();
        details.fingerprint = Some(fingerprint.into());
        baseline.seed_status_cache_for_test(changed, std::time::Duration::ZERO);
        for target in targets(&state).as_array().unwrap() {
            assert_ne!(
                target["state"], "ready",
                "new baseline cannot qualify the old overlay: {target}"
            );
        }
        {
            let guard = state.search_engine.lock().unwrap();
            let engine = guard.as_ref().unwrap();
            engine
                .store()
                .save_baseline_manifest(&bsl_search::WorkspaceBaselineManifest {
                    snapshot_id: snapshot_id.into(),
                    snapshot_fingerprint: Some(fingerprint.into()),
                    files: vec![],
                })
                .unwrap();
            engine.initialize_workspace_overlay_clean().unwrap();
        }
        assert_eq!(targets(&state)[0]["state"], "ready");
        assert_eq!(targets(&state)[1]["state"], "ready");
        let _held = state.search_engine.lock().unwrap();
        let busy = targets(&state);
        assert_eq!(busy[0]["state"], "unknown", "remote lexical requires engine snapshot: {busy}");
        assert_eq!(busy[0]["reason_code"], "snapshot_unavailable", "{busy}");
    }
    baseline.seed_status_cache_for_test(qualified.clone(), std::time::Duration::ZERO);
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .store()
        .save_baseline_manifest(&bsl_search::WorkspaceBaselineManifest {
            snapshot_id: "qualified".into(),
            snapshot_fingerprint: Some("fingerprint".into()),
            files: vec![],
        })
        .unwrap();
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .initialize_workspace_overlay_clean()
        .unwrap();
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .mark_workspace_key_dirty(bsl_search::FileKey::configuration("Pending.bsl"))
        .unwrap();
    assert_eq!(targets(&state)[1]["state"], "waiting");
    assert_eq!(targets(&state)[1]["reason_code"], "overlay_pending");
    assert_eq!(targets(&state)[0]["state"], "waiting");
    assert_eq!(
        targets(&state)[0]["reason_code"],
        "overlay_pending",
        "a present baseline with overlay debt is pending overlay work, not an absent baseline"
    );
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::Failed("private diagnostic".into());
    assert_eq!(targets(&state)[1]["state"], "failed", "known failure wins over dirty overlay");
    assert_eq!(targets(&state)[1]["reason_code"], "native_failure");
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::EmbeddingFailed(
        bsl_search::EmbeddingFailure::new(bsl_search::EmbeddingFailureCode::EmbeddingTimeout),
    );
    assert_eq!(targets(&state)[1]["state"], "failed", "a typed overlay failure is not pending");
    assert_eq!(targets(&state)[1]["reason_code"], "native_failure");
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::Superseded;
    assert_eq!(targets(&state)[1]["state"], "superseded");
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::NoLocalDiffs;
    state
        .search_engine
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .initialize_workspace_overlay_clean()
        .unwrap();
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::Pending;
    assert_eq!(targets(&state)[1]["reason_code"], "overlay_pending");
    *state.overlay_warmup.lock().unwrap() = OverlayWarmupState::NoLocalDiffs;
    // Lexical readiness is independent of the semantic verdict: Phase A published, the scan is
    // clean and the baseline identity is qualified, so the lexical target stays ready while the
    // semantic half runs, fails, is disabled or has not started.
    for runtime in [
        SemanticRuntimeStatus::Disabled,
        SemanticRuntimeStatus::Indexing,
        SemanticRuntimeStatus::OverlaySyncing,
        SemanticRuntimeStatus::Failed("overlay sync failed".to_owned()),
        SemanticRuntimeStatus::Ready,
    ] {
        *state.semantic_runtime.lock().unwrap() = runtime.clone();
        assert_eq!(
            targets(&state)[0]["state"],
            "ready",
            "lexical readiness must not depend on {runtime:?}"
        );
    }
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    baseline.seed_status_cache_for_test(qualified.clone(), std::time::Duration::from_secs(60));
    assert_eq!(targets(&state)[1]["state"], "unknown");
    assert_eq!(targets(&state)[1]["reason_code"], "stale_generation");
    assert_eq!(
        targets(&state)[0]["state"],
        "unknown",
        "expired evidence is not an absent baseline"
    );
    assert_eq!(targets(&state)[0]["reason_code"], "stale_generation");
    let mut unverified = qualified.clone();
    unverified.semantic_details.as_mut().unwrap().publication.as_mut().unwrap().complete = false;
    baseline.seed_status_cache_for_test(unverified, std::time::Duration::ZERO);
    assert_eq!(targets(&state)[1]["reason_code"], "coverage_unverified");
    let mut mismatch = qualified;
    mismatch.semantic_details.as_mut().unwrap().publication.as_mut().unwrap().dimension = 8;
    baseline.seed_status_cache_for_test(mismatch, std::time::Duration::ZERO);
    assert_eq!(targets(&state)[1]["reason_code"], "identity_unverified");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "qualification does not submit actor work");
    assert!(!baseline.status_probe_refreshing_for_test(), "qualification does not start a probe");
}

#[tokio::test]
async fn indexing_query_provider_failure_preserves_qualified_index() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let path = dir.path().join("search.db");
    let url = super::test_support::spawn_mock_embedding_server(vec![1.0, 0.0, 0.0]);
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    let mut engine =
        SearchEngine::new(&path, super::test_support::mock_semantic_config(&url)).unwrap();
    engine.index_directory(dir.path(), None).unwrap();
    drop(engine);
    let mut engine =
        SearchEngine::new(&path, super::test_support::mock_semantic_config("http://127.0.0.1:0"))
            .unwrap();
    engine.set_workspace_root(dir.path());
    engine.initialize_workspace_overlay_clean().unwrap();
    engine.observe_semantic_boot_coverage(
        engine.chunk_count().ok(),
        engine.embedding_count_by_collection("code").ok(),
    );
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.search_engine.lock().unwrap() = Some(engine);
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Ready;
    let server = McpServer::new(McpProfile::Workspace, state);
    let body = dispatch(&server, McpProfile::Workspace, "search_code", "Needle").await;
    assert_scope(&body, &["lexical", "semantic"]);
    assert!(!body["hits"].as_array().unwrap().is_empty());
    assert!(body["degraded"].is_string());
    assert_eq!(body["indexing"]["targets"][1]["state"], "ready");
}

#[test]
fn indexing_workspace_responses_defensive_retry() {
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Indexing;
    let pass = state.index_progress.begin_pass();
    pass.token().set_totals(1, 8, 2);
    pass.token().advance(4, 1);
    // search_call currently never emits Superseded; retain proof for the shared defensive funnel.
    let retry = crate::cancellable_answer(
        crate::diagnostics_state::CallOutcome::Superseded,
        "search",
        std::time::Instant::now(),
        || crate::tools::search::search_not_ready("retry", &state.index_progress, "search_code"),
    )
    .unwrap();
    let response =
        crate::finish_indexed_search(retry, state.workspace_indexing(), Some(6000), false).unwrap();
    let body = response.structured_content.unwrap();
    assert_scope(&body, &["lexical", "semantic"]);
    assert_eq!(body["status"], "not_ready");
    assert_eq!(
        body["progress"]["chunks"]["done"],
        body["indexing"]["targets"][1]["progress"]["completed"]
    );
    assert_eq!(body["progress"]["pct"], 50);
}

/// One `search_code` through the tool, refusals included.
async fn search_code(
    server: &McpServer,
    query: &str,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    let params = json!({"action": "search_code", "query": query});
    server
        .workspace_search(
            Parameters(serde_json::from_value(params).unwrap()),
            CancellationToken::new(),
        )
        .await
}

/// A workspace booted for real over the cache `layout`, once its search initialization is over.
fn booted(workspace: &std::path::Path, layout: &WorkspaceCacheLayout) -> SharedState {
    let root = workspace.canonicalize().unwrap();
    let state = SharedState::workspace_with_cache(
        root,
        layout.clone(),
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    assert!(
        crate::change_hub::test_support::eventually(|| !state.search_initializing()),
        "the search initialization ends"
    );
    state
}

/// The record of another live process of this version that holds the cache directory.
fn foreign_lease(generation: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    json!({
        "generation": generation, "token": 7, "pid": 424242, "heartbeat_secs": now.as_secs(),
        "version": env!("CARGO_PKG_VERSION"),
    })
    .to_string()
}

/// An index that cannot be opened is not an index being built: the next request meets the same
/// file, so the answer names the failure and gives no time to come back at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::await_holding_lock,
    reason = "the env lock must span the boots; the embedding configuration is process-global"
)]
async fn search_code_names_the_failure_of_an_index_that_did_not_open() {
    let _env_lock = super::test_support::env_lock();
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    let cache = stdx::test_temp::tempdir().unwrap();
    let layout = WorkspaceCacheLayout::from_root(cache.path().to_path_buf());
    std::fs::write(layout.search_db_path(), "not a database ".repeat(1_000)).unwrap();

    let state = booted(dir.path(), &layout);
    assert_eq!(targets(&state)[0]["state"], "failed", "the stand needs an index that failed");
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    let refused = search_code(&server, "Needle").await.expect_err("nothing will serve this");
    let data = refused.data.expect("the refusal is machine-readable");
    assert_eq!(data["reasonCode"], targets(&state)[0]["reason_code"], "one reason, two places");
    assert!(data.get("retry_after_ms").is_none(), "{data}");
    assert!(refused.message.contains("not a database"), "the cause is named: {}", refused.message);
    // The cache directory is named after a hash, so the file is not one to be found by guessing.
    let file = layout.search_db_path().display().to_string();
    assert!(refused.message.contains(&file), "the file is named: {}", refused.message);
    assert_eq!(
        crate::tools::search::index_initialization(&state, McpProfile::Workspace),
        crate::tools::search::EmptyIndex::Refused(refused.message.to_string()),
        "`status` gives the same reason"
    );

    // A newer generation took the workspace meanwhile: reconnecting helps, whatever failed here.
    std::fs::write(layout.lease_path(), foreign_lease(99)).unwrap();
    assert!(!state.workspace_lease.owns_caches_now(), "the successor owns the caches");
    let refused = search_code(&server, "Needle").await.expect_err("nothing will serve this");
    assert_eq!(refused.data.unwrap()["reasonCode"], "cache_unavailable", "{}", refused.message);

    // While an initialization runs, the same empty slot is worth waiting for.
    state.hold_search_initialization_for_test();
    let body = search_code(&server, "Needle").await.unwrap().structured_content.unwrap();
    assert_eq!(body["status"], "not_ready");
    assert_eq!(body["detail"], "Search index is being built, please try again in a moment.");
    assert_eq!(body["retry_after_ms"], 1500);
    server.shutdown();
}

/// A cache held by another process is worth waiting for only while the boot itself waits for it.
/// Once the holder leaves, the same process builds the index with no restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::await_holding_lock,
    reason = "the env lock must span the boot; the embedding configuration is process-global"
)]
async fn search_code_waits_for_a_held_cache_and_serves_once_it_is_free() {
    let _env_lock = super::test_support::env_lock();
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    let cache = stdx::test_temp::tempdir().unwrap();
    let layout = WorkspaceCacheLayout::from_root(cache.path().to_path_buf());
    std::fs::write(layout.lease_path(), foreign_lease(1)).unwrap();

    let root = dir.path().canonicalize().unwrap();
    let state = SharedState::workspace_with_cache(
        root,
        layout.clone(),
        bsl_platform::ProcessPlatform::instance(),
    )
    .unwrap();
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    let body = search_code(&server, "Needle").await.unwrap().structured_content.unwrap();
    assert_eq!(body["status"], "not_ready");
    assert_eq!(body["retry_after_ms"], 1500);
    let holder_named = body["detail"].as_str().unwrap().to_owned();
    assert!(holder_named.contains("424242"), "{holder_named}");
    assert!(holder_named.contains("--cache-dir"), "{holder_named}");

    // The boot gives up only after minutes; a lowered flag is what it leaves behind.
    state.workspace_search_initializing.store(false, Ordering::Relaxed);
    let refused = search_code(&server, "Needle").await.expect_err("nobody waits any more");
    assert_eq!(refused.message, holder_named, "one text for both");
    let data = refused.data.expect("the refusal is machine-readable");
    assert_eq!(data["reasonCode"], "cache_unavailable");
    assert!(data.get("retry_after_ms").is_none(), "{data}");
    state.hold_search_initialization_for_test();

    std::fs::remove_file(layout.lease_path()).unwrap();
    assert!(
        crate::change_hub::test_support::eventually(|| state
            .search_engine
            .lock()
            .is_ok_and(|engine| engine.is_some())),
        "the boot takes the freed directory"
    );
    let body = search_code(&server, "Needle").await.unwrap().structured_content.unwrap();
    assert_eq!(body["total"], 1, "{body}");
    server.shutdown();
}

/// "Not found" and "not read" are different answers, and the first boot over a tree has to tell
/// them apart as every later one does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::await_holding_lock,
    reason = "the env lock must span the boots; the embedding configuration is process-global"
)]
async fn search_code_says_that_a_file_was_not_read_from_the_first_boot_on() {
    let _env_lock = super::test_support::env_lock();
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    // `Функция` in windows-1251.
    std::fs::write(dir.path().join("Old.bsl"), b"\xd4\xf3\xed\xea\xf6\xe8\xff").unwrap();

    let cache = stdx::test_temp::tempdir().unwrap();
    let layout = WorkspaceCacheLayout::from_root(cache.path().to_path_buf());
    for boot in ["cold", "warm"] {
        let state = booted(dir.path(), &layout);
        let server = McpServer::new(McpProfile::Workspace, state);
        let body = search_code(&server, "Absent").await.unwrap().structured_content.unwrap();
        assert_eq!(body["total"], 0);
        let reasons = body["freshness"]["completeness"]["reasons"].as_array().unwrap();
        let unread = reasons.iter().find(|reason| reason["code"] == "unreadable_files");
        assert_eq!(
            unread.unwrap_or_else(|| panic!("{boot} boot: {body}"))["detail"],
            "1 file(s) could not be read"
        );
        // Waiting reads nothing here, so a first boot must not call this catching up.
        let waits = reasons.iter().any(|reason| reason["code"] == "index_building");
        assert!(boot == "warm" || !waits, "{boot} boot: {body}");
        server.shutdown();
    }
}

/// A cache directory owned by another workspace will never be claimed by waiting, so `search_code`
/// refuses it immediately with `cache_unavailable` instead of asking the caller to wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::await_holding_lock,
    reason = "the env lock must span the boot; the embedding configuration is process-global"
)]
async fn search_code_refuses_foreign_workspace_cache_without_waiting() {
    let _env_lock = super::test_support::env_lock();
    let dir = stdx::test_temp::tempdir().unwrap();
    std::fs::write(dir.path().join("Configuration.xml"), "<Configuration/>").unwrap();
    std::fs::write(dir.path().join("Module.bsl"), "Процедура Needle()\nКонецПроцедуры").unwrap();
    let root = dir.path().canonicalize().unwrap();
    let other = stdx::test_temp::tempdir().unwrap();
    let cache = stdx::test_temp::tempdir().unwrap();
    let layout =
        WorkspaceCacheLayout::from_root(cache.path().to_path_buf()).with_workspace(root.clone());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    std::fs::write(
        layout.lease_path(),
        json!({
            "generation": 1,
            "token": 7,
            "pid": 424242,
            "heartbeat_secs": now.as_secs(),
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": other.path().canonicalize().unwrap().display().to_string(),
        })
        .to_string(),
    )
    .unwrap();

    let state = booted(&root, &layout);
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    // Even if a request arrives while the boot flag is still up, a foreign workspace is never
    // waited on.
    state.hold_search_initialization_for_test();
    let refused = search_code(&server, "Needle").await.expect_err("foreign cache never clears");
    let data = refused.data.expect("the refusal is machine-readable");
    assert_eq!(data["reasonCode"], "cache_unavailable", "{}", refused.message);
    assert!(data.get("retry_after_ms").is_none(), "{data}");
    assert!(refused.message.contains("serves workspace"), "{}", refused.message);
    let status = server
        .workspace_search(
            Parameters(serde_json::from_value(json!({"action": "status"})).unwrap()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status_body = status.structured_content.expect("status is structured");
    assert_eq!(status_body["state"], "failed", "{status_body}");
    assert_eq!(
        status_body["indexing"]["targets"][0]["state"], "failed",
        "unconditional cache refusal during boot must mark lexical failed too: {status_body}"
    );

    // Once the boot finishes, the refusal stays `cache_unavailable` even if the lease file goes
    // away and heartbeat later claims the directory.
    state.workspace_search_initializing.store(false, Ordering::Release);
    std::fs::remove_file(layout.lease_path()).unwrap();
    assert!(state.workspace_lease.owns_caches_now(), "lease recovered after boot gave up");
    let still_refused =
        search_code(&server, "Needle").await.expect_err("boot is single-shot and stays refused");
    assert_eq!(
        still_refused.data.unwrap()["reasonCode"],
        "cache_unavailable",
        "{}",
        still_refused.message
    );
    server.shutdown();
}

/// A recorded retry-budget exhaustion still classifies as `cache_unavailable` without an active
/// lease refusal, and an abandoned init thread never traps callers in `not_ready`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_code_keeps_cache_refusal_after_recovery_and_fails_on_abandoned_init() {
    let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.semantic_runtime.lock().unwrap() = SemanticRuntimeStatus::Failed(
        missing_index::WORKSPACE_LEASE_RETRY_EXHAUSTED_ERROR.to_owned(),
    );
    let server = McpServer::new(McpProfile::Workspace, state.clone());
    let refused = search_code(&server, "Needle").await.expect_err("retry budget exhausted");
    assert_eq!(refused.data.unwrap()["reasonCode"], "cache_unavailable", "{}", refused.message);
    server.shutdown();

    let abandoned = SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *abandoned.search_consumer.lock().unwrap() = ConsumerPhase::Abandoned;
    let server = McpServer::new(McpProfile::Workspace, abandoned.clone());
    let refused = search_code(&server, "Needle").await.expect_err("abandoned init will not build");
    assert_eq!(refused.data.unwrap()["reasonCode"], "native_failure", "{}", refused.message);
    let status = server
        .workspace_search(
            Parameters(serde_json::from_value(json!({"action": "status"})).unwrap()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status_body = status.structured_content.expect("status is structured");
    assert_eq!(status_body["state"], "failed", "{status_body}");
    assert_eq!(
        status_body["indexing"]["targets"][0]["state"], "failed",
        "lexical target must agree with failed status: {status_body}"
    );
    // When `search_consumer` is momentarily contended, lexical reports `unknown` instead of
    // falsely claiming `waiting`/`initializing`.
    let _held = abandoned.search_consumer.lock().unwrap();
    let contended = serde_json::to_value(abandoned.workspace_indexing()).unwrap();
    assert_eq!(contended["targets"][0]["state"], "unknown", "{contended}");
    drop(_held);
    server.shutdown();
}
