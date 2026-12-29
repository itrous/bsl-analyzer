//! Public broker protocol, shared with the native Windows test target.
use super::*;

#[path = "worktree/graph.rs"]
mod graph;
#[path = "worktree/outputs.rs"]
mod outputs;
#[path = "worktree/tools.rs"]
mod tools;
#[path = "worktree/vectors.rs"]
mod vectors;

const CONSUMER: &str = include_str!("../fixtures/shared_workspace_analysis_s6/extensions/consumer/CommonModules/Потребитель/Ext/Module.bsl");
const CALLER_PATH: &str = "extensions/consumer/CommonModules/Потребитель/Ext/Module.bsl";
const MODULE: &str = "CommonModules/Общий/Ext/Module.bsl";
const PROVIDER_B: &str = "Поставщик=extensions/provider-b";
const PROVIDER_C: &str = "Поставщик=extensions/provider-c";

fn clean_env(cache: &Path, runtime: &Path) -> EnvGuard {
    let mut env = isolated_backend_env(cache, runtime);
    for key in [
        "BSL_WORKTREE_EXTENSIONS",
        "EMBEDDING_API_KEY",
        "EMBEDDING_URL",
        "EMBEDDING_MODEL",
        "EMBEDDING_PROVIDER",
        "BSL_SEARCH_BASELINE_CONFIG",
        "BSL_SEARCH_BASELINE_PG_SCHEMA",
        "BSL_SEARCH_REFERENCE_PG_SCHEMA",
        "BSL_ONEC_PASSWORD",
        "BSL_ONEC_CONNECTIONS_FILE",
    ] {
        env.remove(key);
    }
    env
}

fn position(source: &str, name: &str) -> (u64, usize) {
    let (line, text) = source.lines().enumerate().find(|(_, s)| s.contains(name)).unwrap();
    (line as u64, text[..text.find(name).unwrap()].encode_utf16().count())
}

fn is_worktree_loading(error: &rmcp::ServiceError) -> bool {
    matches!(
        error,
        rmcp::ServiceError::McpError(error)
            if error.data.as_ref().is_some_and(|data| {
                data["code"] == "worktree_loading" && data["retry"] == true
            })
    )
}

/// The answer of the tool itself. A session republishes its view in the background, and a call
/// that meets it gets `worktree_loading` with `retry: true`: only that refusal is asked again.
async fn settled(
    client: &Client,
    request: CallToolRequestParams,
) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
    tokio::time::timeout(test_utils::wait::hang_guard(Duration::from_secs(60)), async {
        loop {
            match client.call_tool(request.clone()).await {
                Err(error) if is_worktree_loading(&error) => {}
                reply => return reply,
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the worktree never finished loading for {}", request.name))
}

async fn answer(client: &Client, tool: &'static str, args: Value) -> Value {
    tokio::time::timeout(test_utils::wait::ceiling(Duration::from_secs(60)), async {
        let args = args.as_object().unwrap();
        loop {
            let request = CallToolRequestParams::new(tool).with_arguments(args.clone());
            match settled(client, request).await {
                Ok(reply) => {
                    let body = reply
                        .structured_content
                        .as_ref()
                        .unwrap_or_else(|| panic!("{tool}: {reply:?}"));
                    if !matches!(body["status"].as_str(), Some("loading" | "not_ready")) {
                        if body.get("coverage").is_some() {
                            let text = &reply.content[0].as_text().unwrap().text;
                            assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), body);
                        }
                        return body.clone();
                    }
                }
                Err(error) => panic!("{tool}: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never received a ready {tool} result"))
}

async fn card(client: &Client, caller: &Path, source: &str, name: &str) -> Value {
    let (line, column) = position(source, name);
    answer(client, "symbol_info", json!({"path":caller,"line":line,"column":column})).await
}

fn check_target(card: &Value, ty: &str, root: &str) {
    assert_eq!(card["status"], "ok", "{card}");
    assert_eq!(card["return_type"], ty, "{card}");
    let target = &card["definitions"][0]["location"];
    assert_eq!(target["root_id"], root, "{card}");
    assert_eq!(target["path"], MODULE, "{card}");
}

fn editor(root: &Path, binding: &str) -> Lsp {
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command.arg("lsp").env("BSL_WORKTREE_EXTENSIONS", json!([binding]).to_string());
    Lsp::start_command(command, root, json!({}), common::SILENCE)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_sessions_keep_private_modules_on_one_owner() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    for order in ["mcp", "lsp", "together"] {
        attach(order).await;
    }
}

async fn attach(order: &str) {
    let root = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = root.path();
    let caller = root.join(CALLER_PATH);
    let args = ["--worktree-extension", PROVIDER_B];
    let client = mcp_client_with_args(root, "broker", &args);
    let ((b, pb), mut lsp) = match order {
        "mcp" => (client.await, editor(root, PROVIDER_B)),
        "lsp" => {
            let lsp = editor(root, PROVIDER_B);
            (client.await, lsp)
        }
        _ => {
            let dir = root.to_path_buf();
            let (mcp, lsp) =
                tokio::join!(client, tokio::task::spawn_blocking(move || editor(&dir, PROVIDER_B)));
            (mcp, lsp.unwrap())
        }
    };
    let (a, pa) = mcp_client(root).await;
    let (c, pc) = mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_C]).await;
    let diagnostics = lsp.open(&caller, CONSUMER);
    assert!(diagnostics.to_string().contains("UnresolvedBareCall"), "{diagnostics}");
    let uri = lsp_types::Url::from_file_path(&caller).unwrap();
    let target =
        lsp_types::Url::from_file_path(root.join("extensions/provider-b").join(MODULE)).unwrap();
    let (line, column) = position(CONSUMER, "ДатьЧисло");
    let (response, id) = request_definition_until_ready(&mut lsp, 2, &uri, line, column);
    assert!(common::definition_targets_file(&response["result"], &target), "{response}");
    check_target(&card(&b, &caller, CONSUMER, "ДатьЧисло").await, "Число", "extensions/provider-b");
    check_target(
        &card(&a, &caller, CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
    for (client, name) in [(&b, "ДатьСтроку"), (&a, "ДатьЧисло"), (&c, "ДатьЧисло")]
    {
        let missing = card(client, &caller, CONSUMER, name).await;
        assert!(
            missing["return_type"].is_null()
                && missing["definitions"].as_array().is_none_or(Vec::is_empty),
            "{missing}"
        );
    }
    for (client, name) in [(&b, "ДатьЧисло"), (&c, "ДатьФлаг")] {
        let hit =
            answer(client, "search", json!({"action":"search_code","query":name,"limit":1})).await;
        assert_eq!(hit["hits"][0]["origin"], "session", "{hit}");
        assert_eq!(hit["worktree_vectors"]["requests"], 0, "{hit}");
    }
    let markers = wait_for_owner_markers(runtime.path(), order, 3, 1).await;
    assert_owner_counts(&markers, 3, 1);
    let mut next = id + 1;
    if order == "lsp" {
        editor_changes(&mut lsp, &mut next, root, &a, &b).await;
    }
    assert!(lsp.shutdown(next).success());
    lsp.assert_protocol_clean();
    close_broker_client(b, pb).await;
    close_broker_client(c, pc).await;
    close_broker_client(a, pa).await;
}

#[cfg(any(unix, windows))]
fn link_directory(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // mklink treats a forward slash in a fixture path as the start of a switch.
        let status = StdCommand::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link.components().collect::<PathBuf>())
            .arg(target.components().collect::<PathBuf>())
            .status()
            .expect("create test junction");
        assert!(status.success(), "junction creation failed");
    }
}

#[cfg(windows)]
#[test]
fn worktree_junction_accepts_mixed_separators_in_both_paths() {
    let _lock = PROTOCOL_ENV_LOCK.blocking_lock();
    let dir = stdx::test_temp::tempdir().unwrap();
    let target = dir.path().join("extensions/Мой модуль");
    let alias = dir.path().join("links/Тестовая замена");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    link_directory(&target, &alias);
    assert_eq!(alias.canonicalize().unwrap(), target.canonicalize().unwrap());
}

fn mcp_command(root: &Path, binding: &str) -> StdCommand {
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command
        .current_dir(root)
        .args(["mcp", "serve", "--profile", "workspace", "-s"])
        .arg(root)
        .args(["--worktree-extension", binding]);
    command
}

fn expect_rejection(cmd: &mut StdCommand, reason: &str) {
    let output = cmd.output().expect("broker proxy");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success() && output.stdout.is_empty(), "{output:?}");
    assert!(stderr.contains(reason) && !stderr.contains("serving stdio"), "{stderr}");
}

#[cfg(any(unix, windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_junction_and_pid_fail_closed_without_another_owner() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let root = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = root.path();
    let alias = root.join("alias");
    let binding = "Поставщик=alias";
    let replacement = root.join("extensions/provider-b");
    link_directory(&replacement, &alias);
    let output = replacement.join("forbidden");
    for variable in ["BSL_MCP_DAEMON_LOG", "BSL_LOG_FILE"] {
        expect_rejection(
            mcp_command(root, binding).env(variable, output.join("daemon.log")),
            "overlaps",
        );
    }
    expect_rejection(
        mcp_command(root, PROVIDER_B).env("BSL_CACHE_DIR", alias.join("forbidden")),
        "overlap",
    );
    assert!(!output.exists());
    expect_rejection(mcp_command(root, binding).env("BSL_MCP_BROKER", "0"), "requires");
    expect_rejection(&mut mcp_command(root, "Unknown=alias"), "unknown worktree");
    assert!(backend_markers(runtime.path()).is_empty());

    let (a, pa) = mcp_client(root).await;
    let caller = root.join(CALLER_PATH);
    check_target(
        &card(&a, &caller, CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
    if mcp_server::broker::peer_pid_available() {
        expect_rejection(
            mcp_command(root, binding)
                .args(["--mode", "broker-required", "--backend-pid"])
                .arg(std::process::id().to_string()),
            "supervised pid",
        );
    }
    expect_rejection(
        mcp_command(root, binding).env("BSL_MCP_DAEMON_LOG", output.join("daemon.log")),
        "overlap",
    );
    assert!(!output.exists());
    let (b, pb) = mcp_client_with_args(root, "broker", &["--worktree-extension", binding]).await;
    let resolved = card(&b, &caller, CONSUMER, "ДатьЧисло").await;
    assert_eq!(resolved["return_type"], "Число", "{resolved}");
    std::fs::rename(&alias, root.join("prior-link")).unwrap();
    link_directory(&root.join("extensions/provider-c"), &alias);
    let result = settled(&b, dead_mcp()).await;
    let Err(rmcp::ServiceError::McpError(error)) = result else {
        panic!("lost binding: {result:?}")
    };
    assert_eq!(error.data.unwrap()["code"], "worktree_unavailable");
    check_target(
        &card(&a, &caller, CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
    close_broker_client(b, pb).await;
    let (c, pc) = mcp_client_with_args(root, "broker", &["--worktree-extension", binding]).await;
    let flag =
        answer(&c, "search", json!({"action":"search_code","query":"ДатьФлаг","limit":1})).await;
    assert_eq!(flag["hits"][0]["origin"], "session", "{flag}");
    let markers = wait_for_owner_markers(runtime.path(), "junction fail closed", 3, 0).await;
    assert_owner_counts(&markers, 3, 0);
    close_broker_client(c, pc).await;
    close_broker_client(a, pa).await;
}

fn number_hover(lsp: &mut Lsp, next: &mut u64, caller: &lsp_types::Url, expected: &str) {
    let bound = std::time::Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    loop {
        let (reply, last) = request_hover_until_ready(lsp, *next, caller, 8, 7);
        *next = last + 1;
        if reply["result"].to_string().contains(expected) {
            return;
        }
        assert!(std::time::Instant::now() < bound, "missing {expected} in {reply}");
        std::thread::sleep(Duration::from_millis(40));
    }
}

async fn disk_type(client: &Client, caller: &Path, ty: &str) {
    let bound = tokio::time::Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(45));
    loop {
        let found = card(client, caller, CONSUMER, "ДатьЧисло").await;
        if found["return_type"] == ty {
            return;
        }
        assert!(tokio::time::Instant::now() < bound, "missing {ty} in {found}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn editor_changes(lsp: &mut Lsp, next: &mut u64, root: &Path, main: &Client, saved: &Client) {
    let caller = root.join(CALLER_PATH);
    let uri = lsp_types::Url::from_file_path(&caller).unwrap();
    let target = root.join("extensions/provider-b").join(MODULE);
    let module_uri = lsp_types::Url::from_file_path(&target).unwrap();
    let original = std::fs::read_to_string(&target).unwrap();
    let base_module = root.join("extensions/provider-a").join(MODULE);
    let unchanged = std::fs::read(&base_module).unwrap();
    let rejection = lsp.request(
        *next,
        "bsl/metadataRenamePreview",
        json!({
            "textDocument":{"uri":uri}, "position":{"line":2,"character":19},
            "newName":"НовыйМодуль", "documents":[]
        }),
    );
    *next += 1;
    assert!(
        rejection["error"]["message"].as_str().is_some_and(|s| s.contains("exclusive ownership")),
        "{rejection}"
    );
    assert_eq!(std::fs::read(&base_module).unwrap(), unchanged);
    let buffer = format!(
        "{}\nФункция ТолькоВРедакторе() Экспорт\n    Возврат 1;\nКонецФункции\n",
        original.replace("Возврат 7;", "Возврат Истина;")
    );
    lsp.open(&target, &original);
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
        "textDocument":{"uri":module_uri,"version":2},"contentChanges":[{"text":buffer}]}}));
    number_hover(lsp, next, &uri, "Булево");
    let (line, character) = position(CONSUMER, "ДатьЧисло");
    let (completion, last) = request_until_ready(
        lsp,
        *next,
        "textDocument/completion",
        json!({
            "textDocument":{"uri":uri},"position":{"line":line,"character":character},
            "context":{"triggerKind":2,"triggerCharacter":"."}
        }),
    );
    *next = last + 1;
    assert!(completion["result"].to_string().contains("ТолькоВРедакторе"), "{completion}");
    disk_type(saved, &caller, "Число").await;
    let private =
        answer(saved, "search", json!({"action":"search_code","query":"ТолькоВРедакторе"})).await;
    assert!(!private["hits"].to_string().contains("ТолькоВРедакторе"));
    let outline =
        answer(saved, "outline", json!({"root_id":"extensions/provider-b","path":MODULE})).await;
    assert!(
        outline["members"].to_string().contains("ДатьЧисло")
            && !outline.to_string().contains("ТолькоВРедакторе")
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
    std::fs::write(&target, original.replace("Возврат 7;", "Возврат \"обновлено\";")).unwrap();
    watched_file(lsp, &target, 2);
    disk_type(saved, &caller, "Строка").await;
    number_hover(lsp, next, &uri, "Булево");
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":module_uri}}}));
    number_hover(lsp, next, &uri, "Строка");
    lsp.open(&target, &buffer);
    std::fs::write(&target, &buffer).unwrap();
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didSave","params":{"textDocument":{"uri":module_uri}}}));
    disk_type(saved, &caller, "Булево").await;
    let hit =
        answer(saved, "search", json!({"action":"search_code","query":"ТолькоВРедакторе"})).await;
    assert_eq!(hit["hits"][0]["origin"], "session", "{hit}");
    check_target(
        &card(main, &caller, CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
}

fn uri(path: &Path) -> lsp_types::Url {
    lsp_types::Url::from_file_path(path).unwrap()
}

fn dead_mcp() -> CallToolRequestParams {
    CallToolRequestParams::new("symbol_info")
        .with_arguments(Map::from_iter([("symbol".into(), json!("Общий.ДатьЧисло"))]))
}

fn edit_and_rebind(lsp: &mut Lsp, target: &Path, text: &str, config: &Path, rules: &str) {
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
        "textDocument":{"uri":uri(target), "version":2},
        "contentChanges":[{"text":text}]
    }}));
    let published = |message: &Value| {
        message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["uri"] == uri(target).as_str()
            && message["params"]["version"] == 2
    };
    lsp.wait_for(published);
    common::replace_config(config, rules);
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didSave",
        "params":{"textDocument":{"uri":uri(config)}}}));
    lsp.wait_for(published);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_rebind_retains_an_explicitly_opened_excluded_tab_without_disk_access() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let config = root.join("bsl-analyzer.toml");
    let rules = std::fs::read_to_string(&config)
        .unwrap()
        .replace("[source]", "[source]\nexclude = [\"extensions/provider-a/CommonModules\"]");
    std::fs::write(&config, &rules).unwrap();
    let target = root.join("extensions/provider-b").join(MODULE);
    let text = std::fs::read_to_string(&target).unwrap();
    let mut lsp = editor(root, PROVIDER_B);
    lsp.open(&target, &text);
    let edited = text.replace("ДатьЧисло", "ТолькоВоВкладке");
    let next = rules.replace("exclude = [", "exclude = [\"base/other\", ");
    edit_and_rebind(&mut lsp, &target, &edited, &config, &next);
    let params = json!({"textDocument":{"uri":uri(&target)}});
    let reply = lsp.request(2, "textDocument/documentSymbol", params.clone());
    assert!(reply["result"].to_string().contains("ТолькоВоВкладке"), "{reply}");
    assert!(!reply["result"].to_string().contains("ДатьЧисло"), "{reply}");
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":params}));
    let closed = lsp.request(3, "textDocument/documentSymbol", params);
    assert!(closed["error"].to_string().contains("outside the saved worktree"), "{closed}");
    let markers = wait_for_broker_markers(runtime.path(), "rebind excluded tab", |m| {
        owner_epochs(m).len() >= 2
    })
    .await;
    assert_eq!(owner_epochs(&markers).len(), 2);
    assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    assert!(lsp.shutdown(4).success());
    lsp.assert_protocol_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_rebind_keeps_a_deleted_tilde_name_open_under_a_short_parent() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let config = root.join("bsl-analyzer.toml");
    let rules = std::fs::read_to_string(&config)
        .unwrap()
        .replace("[source]", "[source]\nexclude = [\"base/other\"]");
    let target = root.join("extensions/provider-b/Черновик~1.bsl");
    let text = "Процедура Черновик() Экспорт\nКонецПроцедуры\n";
    std::fs::write(&target, text).unwrap();
    let mut lsp = editor(root, PROVIDER_B);
    lsp.open(&target, text);
    std::fs::remove_file(&target).unwrap();
    let edited = text.replace("Черновик", "ПослеУдаления");
    edit_and_rebind(&mut lsp, &target, &edited, &config, &rules);
    let response =
        lsp.request(2, "textDocument/documentSymbol", json!({"textDocument":{"uri":uri(&target)}}));
    assert!(response["result"].to_string().contains("ПослеУдаления"), "{response}");
    let markers = wait_for_broker_markers(runtime.path(), "rebind deleted tilde", |m| {
        owner_epochs(m).len() >= 2
    })
    .await;
    assert_eq!(owner_epochs(&markers).len(), 2);
    assert!(!target.exists());
    assert!(lsp.shutdown(3).success());
    lsp.assert_protocol_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_rebind_withdraws_newly_excluded_tab_and_keeps_its_latest_edit() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let config = root.join("bsl-analyzer.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    let excluded = original
        .replace("[source]", "[source]\nexclude = [\"extensions/provider-a/CommonModules\"]");
    let target = root.join("extensions/provider-b").join(MODULE);
    let text = std::fs::read_to_string(&target).unwrap();
    let mut lsp = editor(root, PROVIDER_B);
    let before = text.replace("Возврат 7;", "НеизвестныйВызов(); Возврат \"первый\";");
    lsp.open(&target, &before);
    let save_scope = |lsp: &mut Lsp, rules: &str| {
        common::replace_config(&config, rules);
        lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didSave",
            "params":{"textDocument":{"uri":uri(&config)}}}));
    };
    save_scope(&mut lsp, &excluded);
    lsp.wait_for(|message| {
        message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["uri"] == uri(&target).as_str()
            && message["params"]["version"].is_null()
            && message["params"]["diagnostics"].as_array().is_some_and(Vec::is_empty)
    });
    // There are no replayed tabs to wake an editor-side message wait here.
    let markers = wait_for_broker_markers(runtime.path(), "withheld tab", |m| {
        owner_starts(m) >= 2 && attached_sessions(m) >= 2
    })
    .await;
    assert_eq!(owner_epochs(&markers).len(), 2);
    assert_eq!(attached_sessions(&markers), 2);
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
        "textDocument":{"uri":uri(&target), "version":2},
        "contentChanges":[{"text":text.replace("Возврат 7;", "Возврат Истина;")}]
    }}));
    // Synchronize with the relay before the next change of scope.
    let reply = lsp.request(
        2,
        "textDocument/documentSymbol",
        json!({
            "textDocument":{"uri":uri(&target)}
        }),
    );
    assert!(!reply["result"].to_string().contains("ДатьЧисло"), "{reply}");
    save_scope(&mut lsp, &original);
    lsp.wait_for(|message| {
        message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["uri"] == uri(&target).as_str()
            && message["params"]["version"] == 2
    });
    let caller = root.join(CALLER_PATH);
    lsp.open(&caller, CONSUMER);
    let mut next = 3;
    number_hover(&mut lsp, &mut next, &uri(&caller), "Булево");
    assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    assert!(lsp.shutdown(next).success());
    lsp.assert_protocol_clean();
}

#[cfg(any(unix, windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worktree_rebind_replays_checked_buffers_and_crash_does_not_repeat_requests() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let config = root.join("bsl-analyzer.toml");
    let original = format!(
        "{}\n[features]\nworkspaceDiagnostics = \"all\"\n",
        std::fs::read_to_string(&config).unwrap()
    );
    common::replace_config(&config, &original);
    // Keep an ordinary workspace diagnostics sweep streaming while the owner exits.
    let synthetic = root.join("base/Synthetic");
    std::fs::create_dir_all(&synthetic).unwrap();
    for i in 0..256 {
        std::fs::write(
            synthetic.join(format!("Item{i}.bsl")),
            format!("Функция Вариант{i}() Экспорт\n    Возврат {i};\nКонецФункции\n"),
        )
        .unwrap();
    }
    let caller = root.join(CALLER_PATH);
    let target = root.join("extensions/provider-b").join(MODULE);
    let text = std::fs::read_to_string(&target).unwrap();
    let (a, mut pa) =
        mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_B]).await;
    let mut command = StdCommand::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command.args(["lsp", "--worktree-extension", PROVIDER_B]);
    let mut lsp = Lsp::start_command(
        command,
        root,
        json!({"window":{"workDoneProgress":true}}),
        common::SILENCE,
    );
    lsp.open(&caller, CONSUMER);
    lsp.open(&target, &text.replace("Возврат 7;", "Возврат Истина;"));
    let mut next = 3;
    number_hover(&mut lsp, &mut next, &uri(&caller), "Булево");
    disk_type(&a, &caller, "Число").await;
    let first = wait_for_broker_markers(runtime.path(), "initial worktree owner", |m| {
        !owner_epochs(m).is_empty()
    })
    .await;
    let initial = owner_epochs(&first)[0];
    common::replace_config(
        &config,
        &original.replace("extensions/provider-a", "extensions/provider-c"),
    );
    lsp.send(json!({"jsonrpc":"2.0","method":"textDocument/didSave","params":{"textDocument":{"uri":uri(&config)}}}));
    let rebound = wait_for_broker_markers(runtime.path(), "rebind", |m| {
        owner_epochs(m).into_iter().any(|epoch| epoch != initial)
            && m.iter().any(|line| {
                line.contains("session_attached")
                    && trace_field(line, "adapter") == Some("lsp")
                    && trace_field(line, "owner_epoch").is_some_and(|epoch| epoch != initial)
            })
    })
    .await;
    let epoch = owner_epochs(&rebound).into_iter().find(|epoch| *epoch != initial).unwrap();
    let stopped = tokio::time::timeout(common::SILENCE, pa.wait()).await.unwrap().unwrap();
    assert!(stopped.code().is_some());
    assert!(a.call_tool(dead_mcp()).await.is_err());
    number_hover(&mut lsp, &mut next, &uri(&caller), "Булево");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
    let (b, pb) = mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_B]).await;
    disk_type(&b, &caller, "Число").await;
    let entry = wait_for_broker_markers(runtime.path(), "rebound owner", |m| {
        m.iter()
            .filter(|line| {
                line.contains("session_attached") && trace_field(line, "owner_epoch") == Some(epoch)
            })
            .count()
            == 2
    })
    .await;
    let pid = entry
        .iter()
        .find(|line| {
            line.contains("owner_init_start") && trace_field(line, "owner_epoch") == Some(epoch)
        })
        .and_then(|line| trace_field(line, "daemon_pid"))
        .unwrap()
        .parse()
        .unwrap();
    lsp.send(json!({"jsonrpc":"2.0","id":next,"method":"workspace/diagnostic",
        "params":{"previousResultIds":[],"partialResultToken":"private-chunks","workDoneToken":"private-sweep"}}));
    let chunk = lsp.wait_for(|message| {
        (message["method"] == "$/progress" && message["params"]["token"] == "private-chunks")
            || (message["id"] == next && message["method"].is_null())
    });
    assert!(
        chunk["params"]["value"]["items"].as_array().is_some_and(|items| !items.is_empty()),
        "{chunk}"
    );
    kill_exact_test_daemon(pid);
    let exit = lsp
        .wait_for_exit_within(common::SILENCE, "worktree crash")
        .unwrap()
        .expect("LSP proxy stops");
    assert!(!exit.success());
    assert!(b.call_tool(dead_mcp()).await.is_err());
    close_broker_client(b, pb).await;
    assert_eq!(
        owner_starts(&backend_markers(runtime.path())),
        2,
        "no automatic restart after crash"
    );
    let mut restarted = editor(root, PROVIDER_B);
    restarted.open(&caller, CONSUMER);
    let mut next = 2;
    number_hover(&mut restarted, &mut next, &uri(&caller), "Число");
    let fresh =
        wait_for_broker_markers(runtime.path(), "explicit restart", |m| owner_epochs(m).len() == 3)
            .await;
    assert_eq!(owner_starts(&fresh), 3);
    assert!(restarted.shutdown(next).success());
    restarted.assert_protocol_clean();
}

fn graph_id(resolution: &Value) -> &str {
    assert_eq!(resolution["coverage"]["kind"], "graph", "{resolution}");
    let hit = &resolution["result"]["candidates"][0];
    assert_eq!(hit["origin"], "session", "{resolution}");
    hit["address"]["graph_id"].as_str().unwrap()
}

async fn graph(client: &Client, action: &str, params: Value) -> Value {
    let mut args = params;
    args["action"] = json!(action);
    answer(client, "graph", args).await
}

async fn scoped_modules(client: &Client) -> String {
    let request = CallToolRequestParams::new("metadata").with_arguments(Map::from_iter([
        ("action".into(), json!("tree")),
        ("mode".into(), json!("source")),
        ("filter".into(), json!("ОбщиеМодули")),
    ]));
    let response = settled(client, request).await.unwrap();
    assert_ne!(response.is_error, Some(true), "{response:?}");
    response.content[0].as_text().unwrap().text.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_two_roots_project_metadata_references_and_graph_addresses() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let (a, pa) = mcp_client(root).await;
    let (b, pb) = mcp_client_with_args(
        root,
        "broker",
        &[
            "--worktree-extension",
            "Потребитель=extensions/consumer-b",
            "--worktree-extension",
            PROVIDER_B,
            "--enable-tool",
            "references",
        ],
    )
    .await;
    let (other, po) =
        mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_B]).await;
    let new_path = root.join("extensions/consumer-b/CommonModules/НовыйПотребитель/Ext/Module.bsl");
    let text = std::fs::read_to_string(&new_path).unwrap();
    let symbol = card(&b, &new_path, &text, "ДатьЧисло").await;
    check_target(&symbol, "Число", "extensions/provider-b");
    assert_eq!(symbol["schema_version"], "2");
    let callers = symbol["usages"]["top_modules"].as_array().expect("session usage summary");
    assert_eq!(callers.len(), 2, "{symbol}");
    for root in ["extensions/provider-b", "extensions/consumer-b"] {
        assert!(
            callers.iter().any(|entry| {
                entry["location"]["root_id"] == root
                    && entry["module"].is_string()
                    && entry["module"] == entry["location"]["path"]
                    && entry["origin"] == "session"
                    && entry["count"] == 1
            }),
            "{callers:?}"
        );
    }
    let absent = json!({"symbol":"Общий.НесуществующийМетод"});
    let missing = answer(&b, "symbol_info", absent.clone()).await;
    assert_eq!(missing["status"], "not_found", "{missing}");
    let missing = answer(&b, "references", absent).await;
    assert_eq!(missing["outcome"], "not_found", "{missing}");
    let found = scoped_modules(&b).await;
    assert!(found.contains("НовыйПотребитель") && !found.contains("- Потребитель "), "{found}");
    let diag =
        answer(&b, "diagnostics", json!({"action":"file","path":new_path,"min_severity":"hint"}))
            .await;
    assert!(
        diag["result"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == "UnresolvedBareCall"),
        "{diag}"
    );
    let refs = answer(&b, "references", json!({"symbol":"Общий.ДатьЧисло"})).await;
    assert_eq!(refs["schema_version"], "3");
    assert!(
        refs["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["location"]["root_id"] == "extensions/consumer-b"),
        "{refs}"
    );
    let result = graph(&b, "resolve", json!({"query":"ДатьЧисло"})).await;
    let id = graph_id(&result);
    assert_eq!(refs["anchor"]["graph_id"], id);
    let node = graph(&b, "node", json!({"id":id})).await;
    let location = &node["result"]["node"]["location"];
    assert_eq!(location["root_id"], "extensions/provider-b");
    assert_eq!(location["path"], MODULE);
    let outline =
        answer(&b, "outline", json!({"path":location["path"],"root_id":location["root_id"]})).await;
    assert_eq!(outline["members"][0]["name"], "ДатьЧисло");
    let source = graph(&b, "source", json!({"ids":[id]})).await;
    assert!(source["result"]["items"][0]["source"].as_str().unwrap().contains("Возврат 7;"));
    let incoming = graph(&b, "callers", json!({"id":id,"call_sites":true})).await;
    let edges = incoming["result"]["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{incoming}");
    for edge in edges {
        assert_eq!(edge["origin"], "session");
        assert!(edge.get("to").is_none());
        assert!(edge["call_sites"].as_array().is_some_and(|calls| !calls.is_empty()));
        let outgoing = graph(&b, "callees", json!({"id":edge["from"]})).await;
        assert_eq!(outgoing["result"]["edges"][0]["to"], id);
    }
    let foreign = graph(&other, "source", json!({"ids":[id]})).await;
    assert_eq!(foreign["result"]["items"][0]["error"]["error"], "not_found", "{foreign}");
    assert!(foreign["result"]["items"][0].get("source").is_none());
    let old =
        answer(&b, "search", json!({"action":"search_code","query":"РезультатСтроки","limit":1}))
            .await;
    assert!(old["hits"].as_array().unwrap().iter().all(|h| h["symbol"] != "РезультатСтроки"));
    assert_eq!(old["coverage"]["status"], "partial");
    assert!(old["coverage"]["reason"].is_string());
    let primary = card(&a, &root.join(CALLER_PATH), CONSUMER, "ДатьСтроку").await;
    check_target(&primary, "Строка", "extensions/provider-a");
    assert_eq!(primary["schema_version"], "1");
    assert!(primary.get("coverage").is_none());

    let new_body = text.replace("ПолучитьРезультат", "ЗаменаПриОбновлении");
    std::fs::write(&new_path, &new_body).unwrap();
    let bound = tokio::time::Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(30));
    loop {
        let now = graph(&b, "resolve", json!({"query":"ЗаменаПриОбновлении"})).await;
        if now["result"]["candidates"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["display"].as_str().is_some_and(|name| name.contains("ЗаменаПриОбновлении"))
            })
        }) {
            break;
        }
        assert!(tokio::time::Instant::now() < bound, "graph did not advance: {now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let expired = graph(&b, "node", json!({"id":id})).await;
    assert_eq!(expired["result"]["error"], "not_found");
    assert_ne!(graph_id(&graph(&b, "resolve", json!({"query":"ДатьЧисло"})).await), id);
    close_broker_client(b, pb).await;
    close_broker_client(other, po).await;
    close_broker_client(a, pa).await;
}

#[cfg(any(unix, windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_alias_loss_requires_reconnect_even_when_the_link_is_restored() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let _env = clean_env(cache.path(), runtime.path());
    let root = project.path();
    let alias = root.join("alias");
    let original = root.join("extensions/provider-a");
    link_directory(&original, &alias);
    let args = ["--worktree-extension", "Поставщик=alias"];
    let (a, pa) = mcp_client_with_args(root, "broker", &args).await;
    let (b, pb) = mcp_client_with_args(
        root,
        "broker",
        &[args[0], args[1], "--worktree-extension", "Потребитель=extensions/consumer-b"],
    )
    .await;
    // The canonical no-op sees the ordinary graph. A mixed session still pins
    // the alias, even though its private index covers only the second root.
    let caller = root.join(CALLER_PATH);
    let target = card(&a, &caller, CONSUMER, "ДатьСтроку").await;
    check_target(&target, "Строка", "extensions/provider-a");
    assert!(target.get("coverage").is_none());
    let hit =
        answer(&b, "search", json!({"action":"search_code","query":"ПолучитьРезультат"})).await;
    assert_eq!(hit["hits"][0]["origin"], "session", "{hit}");

    let before = root.join("before");
    std::fs::rename(&alias, &before).unwrap();
    link_directory(&root.join("extensions/provider-c"), &alias);
    for restored in [false, true] {
        if restored {
            std::fs::rename(&alias, root.join("after")).unwrap();
            std::fs::rename(&before, &alias).unwrap();
        }
        for client in [&a, &b] {
            let result = settled(client, dead_mcp()).await;
            let Err(rmcp::ServiceError::McpError(error)) = result else {
                panic!("lost binding, restored={restored}: {result:?}");
            };
            assert_eq!(error.data.unwrap()["code"], "worktree_unavailable");
        }
    }
    let (c, pc) = mcp_client_with_args(root, "broker", &args).await;
    check_target(
        &card(&c, &caller, CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
    let markers = wait_for_owner_markers(runtime.path(), "worktree alias rebind", 3, 0).await;
    assert_owner_counts(&markers, 3, 0);
    close_broker_client(a, pa).await;
    close_broker_client(b, pb).await;
    close_broker_client(c, pc).await;
}
