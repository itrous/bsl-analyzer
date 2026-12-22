use super::*;

async fn ready_status(client: &Client, unread: u64, after: u64) -> Value {
    tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(30)), async {
        loop {
            let status = graph(client, "status", json!({})).await;
            if status["state"] == "ready"
                && status["unread_files"] == unread
                && status["revision"].as_u64().unwrap() > after
                && (unread != 0 || status["stale"] == false)
            {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("graph status did not reflect the saved module")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_graph_reports_unread_then_recovers_and_serves_demo_callers() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let path = root.join("extensions/provider-b").join(MODULE);
    let source = std::fs::read(&path).unwrap();
    std::fs::write(&path, [0xff]).unwrap();
    let (client, peer) = synthetic_broker(
        Path::new(env!("CARGO_BIN_EXE_bsl-analyzer-app")),
        root,
        runtime.path(),
        &["--worktree-extension", PROVIDER_B],
    )
    .await;
    let schema = graph(&client, "schema", json!({})).await;
    assert_eq!(schema["schema_version"], "38");
    assert!(schema["neighbors_result"]["in_total"].is_string());
    assert!(schema["neighbors_result"]["out_total"].is_string());
    let missing = ready_status(&client, 1, 0).await;
    assert_eq!(missing["stale"], true, "{missing}");
    assert!(missing["files"].as_u64().unwrap() >= 1);
    std::fs::write(&path, source).unwrap();
    let restored = ready_status(&client, 0, missing["revision"].as_u64().unwrap()).await;
    assert_eq!(restored["files"], missing["files"]);
    assert_eq!(restored["reload"], "none");
    assert!(matches!(restored["drift_watch"].as_str(), Some("watching" | "polling")));

    let resolution = graph(&client, "resolve", json!({"query":"ДатьЧисло"})).await;
    let id = graph_id(&resolution);
    let body = graph(&client, "source", json!({"ids":[id]})).await;
    assert!(body["result"]["items"][0]["source"].as_str().unwrap().contains("Возврат 7;"));
    let incoming = graph(&client, "callers", json!({"id":id,"call_sites":true})).await;
    let result = &incoming["result"];
    assert_eq!(result["in_total"], 1, "{incoming}");
    assert!(result.get("out_total").is_none());
    assert_eq!(result["nodes"][0]["name"], "УдвоитьРезультат");
    let caller = &result["nodes"][0]["id"];
    let edge = &result["edges"][0];
    assert!(edge.get("to").is_none());
    assert_eq!(&edge["from"], caller);
    assert_eq!(edge["call_sites_total"], 1);
    let outgoing = graph(&client, "callees", json!({"id":caller})).await;
    let result = &outgoing["result"];
    assert_eq!(result["out_total"], 1);
    assert!(result.get("in_total").is_none());
    assert!(result["edges"][0].get("from").is_none());
    assert_eq!(result["edges"][0]["to"], id);

    let limited = graph(
        &client,
        "neighbors",
        json!({"id":id,"dir":"both",
        "max_nodes":0,"detail":"bodies","max_output_tokens":0}),
    )
    .await;
    let result = &limited["result"];
    assert_eq!(result["in_total"], 1);
    assert_eq!(result["out_total"], 0);
    assert_eq!(result["total"], 1);
    assert_eq!(result["returned"], 0);
    assert_eq!(result["dropped_count"], 1);
    assert_eq!(result["connectors_dropped"], true);
    assert_eq!(result["dropped"][0], *caller);
    assert_eq!(result["edges"], json!([]));
    assert_eq!(result["root"]["truncated"], true);
    assert!(result["root"].get("source").is_none());
    assert_eq!(result["budget_exhausted"], true);
    close_broker_client(client, peer).await;
}
