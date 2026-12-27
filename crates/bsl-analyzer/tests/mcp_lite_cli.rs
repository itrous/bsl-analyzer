//! Real-process checks for the lite MCP profile: start-up gates, absence of
//! heavy caches/indexes, and per-snapshot help isolation over a shared user cache.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceError, ServiceExt};
use serde_json::{json, Map, Value};

const CORPUS_FIXTURE: &str = include_str!("../../bsl-platform/tests/fixtures/help/corpus.json");

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn write_module(root: &Path, name: &str, body: &str) {
    write(
        root,
        &format!("CommonModules/{name}.xml"),
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject>
  <CommonModule uuid="00000000-0000-0000-0000-0000000000{:02}">
    <Properties><Name>{name}</Name><Server>true</Server></Properties>
  </CommonModule>
</MetaDataObject>"#,
            name.len()
        ),
    );
    write(root, &format!("CommonModules/{name}/Ext/Module.bsl"), body);
}

fn project(root: &Path) {
    write(root, "Configuration.xml", "<Configuration><Name>Конфа</Name></Configuration>");
    write_module(
        root,
        "Чистый",
        "&НаСервере\nПроцедура Чистая() Экспорт\n    А = 1;\nКонецПроцедуры\n",
    );
}

fn clean_command(program: &str) -> Command {
    let mut command = Command::new(program);
    for key in [
        "BSL_LOG",
        "BSL_LOG_FILE",
        "BSL_MCP_BROKER",
        "BSL_CACHE_DIR",
        "BSL_ONEC_PASSWORD",
        "BSL_ONEC_CONNECTIONS_FILE",
        "BSL_PLATFORM_HELP_CORPUS",
        "BSL_SEARCH_BASELINE_CONFIG",
        "EMBEDDING_URL",
        "EMBEDDING_MODEL",
        "EMBEDDING_QUERY_PREFIX",
        "EMBEDDING_DOCUMENT_PREFIX",
        "EMBEDDING_MAX_INPUT_TOKENS",
        "EMBEDDING_TOKENIZER_FILE",
        "EMBEDDING_TOKENIZER_SHA256",
        "BSL_MCP_EFFECTIVE_EMBEDDING_MAX_INPUT_TOKENS",
        "BSL_MCP_EFFECTIVE_EMBEDDING_TOKENIZER_FILE",
        "BSL_MCP_EFFECTIVE_EMBEDDING_TOKENIZER_SHA256",
        "NAPARNIK_TOKEN",
    ] {
        if key == "BSL_PLATFORM_HELP_CORPUS" && cfg!(corpus_contract) {
            continue;
        }
        command.env_remove(key);
    }
    command
}

fn run_rejected(args: &[&str], envs: &[(&str, &str)], expected: &str) -> (bool, String) {
    let mut command = clean_command(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command.output().expect("spawn rejected lite command");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let rejected_before_serve = !output.status.success() && stderr.contains(expected);
    (rejected_before_serve, stderr)
}

struct ChildSession {
    client: RunningService<RoleClient, ()>,
    child: tokio::process::Child,
    logs: tokio::sync::mpsc::UnboundedReceiver<String>,
    seen_logs: Vec<String>,
}

impl ChildSession {
    async fn stop(mut self) {
        let _ = self.client.cancel().await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    async fn wait_log(&mut self, needles: &[&str]) -> String {
        if let Some(line) =
            self.seen_logs.iter().find(|line| needles.iter().any(|needle| line.contains(needle)))
        {
            return line.clone();
        }
        while let Some(line) = self.logs.recv().await {
            self.seen_logs.push(line.clone());
            if needles.iter().any(|needle| line.contains(needle)) {
                return line;
            }
        }
        panic!("child stderr closed before any of {needles:?}; seen: {:#?}", self.seen_logs);
    }
}

const LIVE_ENV: &[&str] = &[
    "BSL_LOG",
    "BSL_LOG_FILE",
    "BSL_MCP_BROKER",
    "BSL_CACHE_DIR",
    "BSL_ONEC_PASSWORD",
    "BSL_ONEC_CONNECTIONS_FILE",
    "BSL_PLATFORM_HELP_CORPUS",
    "BSL_SEARCH_BASELINE_CONFIG",
    "EMBEDDING_URL",
    "EMBEDDING_MODEL",
    "EMBEDDING_QUERY_PREFIX",
    "EMBEDDING_DOCUMENT_PREFIX",
    "EMBEDDING_MAX_INPUT_TOKENS",
    "EMBEDDING_TOKENIZER_FILE",
    "EMBEDDING_TOKENIZER_SHA256",
    "BSL_MCP_EFFECTIVE_EMBEDDING_MAX_INPUT_TOKENS",
    "BSL_MCP_EFFECTIVE_EMBEDDING_TOKENIZER_FILE",
    "BSL_MCP_EFFECTIVE_EMBEDDING_TOKENIZER_SHA256",
    "NAPARNIK_TOKEN",
];

fn clean_tokio_command(program: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    for key in LIVE_ENV {
        if key == &"BSL_PLATFORM_HELP_CORPUS" && cfg!(corpus_contract) {
            continue;
        }
        command.env_remove(key);
    }
    command
}

async fn spawn_lite(root: &Path, extra_args: &[&str], envs: &[(&str, &str)]) -> ChildSession {
    let mut command = clean_tokio_command(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command
        .args(["mcp", "serve", "--profile", "lite", "--source-dir"])
        .arg(root)
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !envs.iter().any(|(key, _)| *key == "BSL_LOG") {
        command.env("BSL_LOG", "info");
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn lite mcp serve");
    let stdout = child.stdout.take().expect("lite stdout");
    let stdin = child.stdin.take().expect("lite stdin");
    let stderr = child.stderr.take().expect("lite stderr");
    let (log_tx, logs) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = log_tx.send(line);
        }
    });
    let client = ().serve((stdout, stdin)).await.expect("lite initialize");
    ChildSession { client, child, logs, seen_logs: Vec::new() }
}

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn call(
    client: &RunningService<RoleClient, ()>,
    tool: &'static str,
    arguments: Value,
) -> Result<rmcp::model::CallToolResult, ServiceError> {
    client.call_tool(CallToolRequestParams::new(tool).with_arguments(args_map(arguments))).await
}

async fn wait_diagnostics_status(session: &mut ChildSession) -> Value {
    // Trigger the lazy first load, then wait for the published readiness event on stderr.
    let _ = call(&session.client, "diagnostics", json!({"action": "status"}))
        .await
        .expect("diagnostics status trigger");
    session
        .wait_log(&["diagnostics resident db ready", "diagnostics resident db build failed"])
        .await;
    let result = call(&session.client, "diagnostics", json!({"action": "status"}))
        .await
        .expect("diagnostics status");
    let body = result.structured_content.expect("status body");
    assert_eq!(body["state"], "ready", "lite resident must publish ready: {body}");
    body
}

async fn wait_search_ready(session: &mut ChildSession) -> Value {
    session
        .wait_log(&["reference search engine ready", "reference search initialization failed"])
        .await;
    let result =
        call(&session.client, "search", json!({"action": "status"})).await.expect("search status");
    let body = result.structured_content.expect("search status body");
    assert_eq!(body["state"], "ready", "lite help index must publish ready: {body}");
    body
}

fn tree_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    if !root.exists() {
        return files;
    }
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.expect("walk cache");
        if entry.file_type().is_file() {
            let path = entry.path().to_path_buf();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            files.push((rel, std::fs::read(&path).unwrap()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_cli_gates_and_format_startup_and_creates_no_workspace_cache() {
    let root = stdx::test_temp::tempdir().unwrap();
    project(root.path());
    let cache = stdx::test_temp::tempdir().unwrap();
    let user_cache = stdx::test_temp::tempdir().unwrap();
    let cache_s = cache.path().to_string_lossy().into_owned();
    let xdg_s = user_cache.path().to_string_lossy().into_owned();
    let missing_connections = root.path().join("missing-onec-connections.json");
    let missing_s = missing_connections.to_string_lossy().into_owned();

    // Invalid starts are refused before any cache is opened or created.
    let base =
        vec!["mcp".to_owned(), "serve".to_owned(), "--profile".to_owned(), "lite".to_owned()];
    let source = root.path().to_string_lossy().into_owned();
    let rejected_envs = [("BSL_CACHE_DIR", cache_s.as_str()), ("XDG_CACHE_HOME", xdg_s.as_str())];
    let invalid_cases: Vec<(Vec<String>, &'static str)> = vec![
        (base.clone(), "--source-dir"),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--mode".into(),
                "broker".into(),
            ],
            "lite profile serves only direct stdio",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--mode".into(),
                "broker-required".into(),
                "--backend-pid".into(),
                "1".into(),
            ],
            "lite profile serves only direct stdio",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--mode".into(),
                "daemon".into(),
            ],
            "lite profile serves only direct stdio",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--mode".into(),
                "http".into(),
                "--port".into(),
                "18080".into(),
            ],
            "lite profile serves only direct stdio",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--cache-dir".into(),
                cache_s.clone(),
            ],
            "does not accept --cache-dir",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--onec-url".into(),
                "http://127.0.0.1/".into(),
            ],
            "--onec-url/--onec-user/--onec-password",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--onec-user".into(),
                "u".into(),
            ],
            "--onec-url/--onec-user/--onec-password",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--onec-password".into(),
                "p".into(),
            ],
            "--onec-url/--onec-user/--onec-password",
        ),
        (
            vec![
                "mcp".into(),
                "serve".into(),
                "--profile".into(),
                "lite".into(),
                "--source-dir".into(),
                source.clone(),
                "--enable-tool".into(),
                "references".into(),
            ],
            "unknown tool 'references'",
        ),
    ];
    for (args, expected) in invalid_cases {
        let (success, stderr) = run_rejected(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            &rejected_envs,
            expected,
        );
        assert!(success, "must reject {args:?} before serve; stderr: {stderr}");
        assert!(!stderr.is_empty(), "rejection of {args:?} must explain itself");
    }
    let envs = [
        ("BSL_MCP_BROKER", "1"),
        ("BSL_CACHE_DIR", cache_s.as_str()),
        ("XDG_CACHE_HOME", xdg_s.as_str()),
        ("BSL_ONEC_CONNECTIONS_FILE", missing_s.as_str()),
    ];
    for extra in [vec!["--enable-tool", "diagnostics"], vec!["--mode", "stdio"]] {
        let mut session = spawn_lite(root.path(), &extra, &envs).await;
        let tools = session.client.list_tools(Default::default()).await.expect("tools/list").tools;
        let mut names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        names.sort();
        assert_eq!(names, ["diagnostics", "search", "syntax_help"]);

        let contract = session
            .client
            .read_resource(ReadResourceRequestParams::new("bsl-analyzer://contract"))
            .await
            .expect("contract resource");
        let [ResourceContents::TextResourceContents { text, .. }] = &contract.contents[..] else {
            panic!("expected contract text");
        };
        let doc: Value = serde_json::from_str(text).unwrap();
        assert_eq!(doc["contract_version"], "3.12");
        assert!(doc["mcp"]["profiles"]["lite"]["tools"].is_array());

        let status = wait_diagnostics_status(&mut session).await;
        assert_eq!(status["state"], "ready");
        assert!(status.get("owns_caches").is_none());
        let file = call(
            &session.client,
            "diagnostics",
            json!({"action": "file", "path": "CommonModules/Чистый/Ext/Module.bsl", "min_severity": "hint"}),
        )
        .await
        .expect("lite diagnostics file");
        assert!(file.structured_content.is_some());
        let search = wait_search_ready(&mut session).await;
        assert_eq!(search["profile"], "lite");
        session.stop().await;
    }

    assert_eq!(
        tree_files(cache.path()),
        Vec::new(),
        "lite leaves BSL_CACHE_DIR empty and creates no project cache leaf, lease or inventory"
    );

    // Control: a real workspace boot over the same tree does populate the project cache.
    let control_cache = stdx::test_temp::tempdir().unwrap();
    let control_cache_s = control_cache.path().to_string_lossy().into_owned();
    let mut command = clean_tokio_command(env!("CARGO_BIN_EXE_bsl-analyzer-app"));
    command
        .args(["mcp", "serve", "--profile", "workspace", "--mode", "stdio", "--source-dir"])
        .arg(root.path())
        .env("BSL_CACHE_DIR", &control_cache_s)
        .env("XDG_CACHE_HOME", &xdg_s)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().expect("control workspace starts");
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let control = ().serve((stdout, stdin)).await.expect("control initialize");
    let _ = control.cancel().await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert!(
        !tree_files(control_cache.path()).is_empty(),
        "the control workspace creates its visible project cache entry"
    );
}

fn corpus_with_marker(marker: &str) -> String {
    let mut corpus: Value = serde_json::from_str(CORPUS_FIXTURE).unwrap();
    let add = corpus["methods"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["type_name"] == "Array" && m["english_name"] == "Add")
        .unwrap();
    add["documentation"]["description"] = Value::String(format!("{marker} description"));
    serde_json::to_string(&corpus).unwrap()
}

fn help_project(root: &Path, config: &str) {
    project(root);
    std::fs::write(root.join("bsl-analyzer.toml"), config).unwrap();
}

async fn help_project_session(root: &Path, xdg: &str) -> ChildSession {
    let xdg_s = xdg.to_owned();
    let envs = [("XDG_CACHE_HOME", xdg_s.as_str()), ("BSL_CACHE_HOME", xdg_s.as_str())];
    spawn_lite(root, &[], &envs).await
}

async fn help_resource(client: &RunningService<RoleClient, ()>) -> Value {
    let read = client
        .read_resource(ReadResourceRequestParams::new("bsl-analyzer://platform-help"))
        .await
        .expect("platform-help resource");
    let [ResourceContents::TextResourceContents { text, .. }] = &read.contents[..] else {
        panic!("expected platform-help text");
    };
    serde_json::from_str(text).expect("platform-help JSON")
}

async fn find_docs(client: &RunningService<RoleClient, ()>, query: &str) -> Value {
    let result = call(client, "search", json!({"action": "find_docs", "query": query, "limit": 5}))
        .await
        .expect("find_docs");
    let body = result.structured_content.expect("find_docs body");
    assert_ne!(body["status"], "not_ready", "help search must be ready: {body}");
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lite_help_is_isolated_per_snapshot_over_one_shared_user_cache() {
    let shared = stdx::test_temp::tempdir().unwrap();
    let shared_s = shared.path().to_string_lossy().into_owned();
    let a = stdx::test_temp::tempdir().unwrap();
    let b = stdx::test_temp::tempdir().unwrap();
    let c = stdx::test_temp::tempdir().unwrap();
    let corpus_a = corpus_with_marker("УникальноеСловоАльфа");
    let corpus_b = corpus_with_marker("УникальноеСловоБета");
    platform_help::package::write_package(
        &a.path().join("pkg"),
        corpus_a.as_bytes(),
        "ci-a",
        Some("8.3.27.101"),
        "test",
    )
    .expect("package A");
    platform_help::package::write_package(
        &b.path().join("pkg"),
        corpus_b.as_bytes(),
        "ci-b",
        Some("8.3.27.202"),
        "test",
    )
    .expect("package B");
    help_project(a.path(), "[platform_help]\nsource = \"external\"\npath = \"pkg\"\n");
    help_project(b.path(), "[platform_help]\nsource = \"external\"\npath = \"pkg\"\n");
    help_project(c.path(), "[platform_help]\nsource = \"none\"\n");

    let mut session_a = help_project_session(a.path(), &shared_s).await;
    wait_search_ready(&mut session_a).await;
    let info_a = help_resource(&session_a.client).await;
    assert_eq!(info_a["source"], "external");
    assert!(info_a["path"].as_str().is_some_and(|path| path.ends_with("pkg")), "{info_a}");
    assert!(info_a["digest"].is_string(), "{info_a}");
    assert_eq!(info_a["version"], "8.3.27.101", "{info_a}");
    assert!(info_a["reason"].is_null(), "{info_a}");
    let hits_a = find_docs(&session_a.client, "УникальноеСловоАльфа").await;
    assert!(hits_a["total"].as_u64().unwrap() >= 1, "{hits_a}");

    // A second process with another package over the same user cache does not replace A.
    let mut session_b = help_project_session(b.path(), &shared_s).await;
    wait_search_ready(&mut session_b).await;
    let info_b = help_resource(&session_b.client).await;
    assert_eq!(info_b["source"], "external");
    assert!(info_b["path"].as_str().is_some_and(|path| path.ends_with("pkg")), "{info_b}");
    assert_ne!(info_b["digest"], info_a["digest"]);
    assert_eq!(info_b["version"], "8.3.27.202", "{info_b}");
    let hits_b = find_docs(&session_b.client, "УникальноеСловоБета").await;
    assert!(hits_b["total"].as_u64().unwrap() >= 1, "{hits_b}");
    let hits_a_again = find_docs(&session_a.client, "УникальноеСловоАльфа").await;
    assert!(hits_a_again["total"].as_u64().unwrap() >= 1, "{hits_a_again}");

    // Source none reports null provenance fields and a reason, with a ready empty index.
    let mut session_c = help_project_session(c.path(), &shared_s).await;
    let status_c = wait_search_ready(&mut session_c).await;
    assert_eq!(status_c["profile"], "lite");
    let info_c = help_resource(&session_c.client).await;
    assert!(info_c["source"].is_null(), "{info_c}");
    assert!(info_c["version"].is_null(), "{info_c}");
    assert!(info_c["path"].is_null(), "{info_c}");
    assert!(info_c["digest"].is_null(), "{info_c}");
    assert!(info_c["reason"].is_string(), "{info_c}");
    let hits_c = find_docs(&session_c.client, "УникальноеСловоАльфа").await;
    assert_eq!(hits_c["total"], 0, "{hits_c}");

    // syntax_help by reference_id from list_platform (external corpus), and search_docs
    // without an embedder.
    let list = call(
        &session_a.client,
        "search",
        json!({"action": "list_platform", "kind": "type", "name": "Массив"}),
    )
    .await
    .expect("list_platform");
    let list_body = list.structured_content.unwrap();
    let reference_id = list_body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"].as_str().is_some_and(|name| name.contains("Массив")))
        .and_then(|item| item["reference_id"].as_str())
        .expect("list_platform reference_id")
        .to_owned();
    let card = call(&session_a.client, "syntax_help", json!({"reference_id": reference_id}))
        .await
        .expect("syntax_help by reference_id");
    assert_eq!(card.structured_content.as_ref().unwrap()["schema_version"], "2");
    let semantic =
        call(&session_a.client, "search", json!({"action": "search_docs", "query": "Массив"}))
            .await
            .expect_err("search_docs without embedder must fail");
    match semantic {
        ServiceError::McpError(error) => {
            assert_eq!(error.code.0, -32602);
            assert!(error.message.contains("EMBEDDING_URL"), "{error}");
        }
        other => panic!("expected invalid params, got {other:?}"),
    }

    session_a.stop().await;
    session_b.stop().await;
    session_c.stop().await;
}
