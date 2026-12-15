use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_outline_and_query_use_the_session_roots() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let executable = OwnedExecutable::copy();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let config = root.join("bsl-analyzer.toml");
    let mut source = std::fs::read_to_string(&config).unwrap();
    source.push_str("\nexclude = [\"extensions/provider-b/Skipped\"]\n");
    std::fs::write(config, source).unwrap();
    let skipped = root.join("extensions/provider-b/Skipped");
    std::fs::create_dir(&skipped).unwrap();
    std::fs::write(skipped.join("Module.bsl"), "Procedure Skipped()\nEndProcedure").unwrap();

    let (client, process) = synthetic_broker(
        &executable.path,
        root,
        runtime.path(),
        &["--worktree-extension", PROVIDER_B],
    )
    .await;
    let resolved = graph(&client, "resolve", json!({"query":"ДатьЧисло"})).await;
    let node = graph(&client, "node", json!({"id":graph_id(&resolved)})).await;
    let location = &node["result"]["node"]["location"];
    let root_id = &location["root_id"];
    assert_eq!(root_id, "extensions/provider-b");
    let outline =
        answer(&client, "outline", json!({"root_id":root_id,"path":location["path"]})).await;
    assert_eq!(outline["members"][0]["name"], "ДатьЧисло", "{outline}");

    for args in [
        json!({"path":"extensions/provider-b/Skipped/Module.bsl"}),
        json!({"path":skipped.join("Module.bsl")}),
        json!({"root_id":root_id,"path":"Skipped/Module.bsl"}),
    ] {
        let reply = answer(&client, "outline", args).await;
        assert_eq!(reply["error"], "not_in_workspace", "{reply}");
        assert!(reply.get("members").is_none(), "{reply}");
    }

    let validate =
        |root_id: &Value| json!({"action":"validate","query":"ВЫБРАТЬ 1","root_id":root_id});
    let reply = answer(&client, "query", validate(root_id)).await;
    assert_eq!(&reply["context"]["asserted_root_id"], root_id, "{reply}");
    let hidden = validate(&json!("extensions/provider-a"));
    let error = client
        .call_tool(
            CallToolRequestParams::new("query").with_arguments(hidden.as_object().unwrap().clone()),
        )
        .await
        .unwrap_err();
    let rmcp::ServiceError::McpError(data) = error else { panic!("{error}") };
    assert_eq!(data.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(data.message.contains("extensions/provider-a"), "{data:?}");

    #[cfg(any(unix, windows))]
    {
        let provider = root.join("extensions/provider-b");
        link_directory(&provider.join("CommonModules/Общий/Ext"), &provider.join("Alias"));
        let alias =
            answer(&client, "outline", json!({"root_id":root_id,"path":"Alias/Module.bsl"})).await;
        assert_eq!(alias["members"], outline["members"], "{alias}");
        assert_eq!(alias["location"]["path"], "Alias/Module.bsl");
        let implicit =
            answer(&client, "outline", json!({"path":provider.join("Alias/Module.bsl")})).await;
        assert_eq!(implicit["location"], alias["location"], "{implicit}");
        assert_eq!(implicit["members"], alias["members"]);

        // The target is itself a permitted source, but this spelling would
        // incorrectly report its declarations as members of the provider.
        link_directory(root.join(CALLER_PATH).parent().unwrap(), &provider.join("OtherRoot"));
        for args in [
            json!({"root_id":root_id, "path":"OtherRoot/Module.bsl"}),
            json!({"path":"extensions/provider-b/OtherRoot/Module.bsl"}),
            json!({"path":provider.join("OtherRoot/Module.bsl")}),
        ] {
            let denied = answer(&client, "outline", args).await;
            assert_eq!(denied["error"], "not_in_workspace", "{denied}");
            assert!(denied.get("members").is_none());
        }
    }
    close_broker_client(client, process).await;
}
