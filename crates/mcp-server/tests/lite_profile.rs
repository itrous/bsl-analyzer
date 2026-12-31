//! The lite profile over a real MCP stdio session: exact surface, input/output
//! projections, refusal before execution, selected-file diagnostics and freshness.

use std::path::Path;

use mcp_server::contract;
use mcp_server::{serve_stream, McpProfile, McpServer, SharedState};
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceError, ServiceExt};
use serde_json::{json, Map, Value};

type Client = RunningService<RoleClient, ()>;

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
    write_module(root, "Сосед", "&НаСервере\nПроцедура С( Экспорт\n");
}

/// Give the whole test binary one private user cache and strip the caller's embedder
/// environment, so a lite help DB never lands in the real cache or contacts a real service.
fn isolated_cache_home() -> &'static Path {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = HOME.get_or_init(|| {
        let dir = stdx::test_temp::tempdir().expect("test cache home");
        // SAFETY: the test binary owns its environment; this runs once before any lite state.
        unsafe {
            std::env::set_var("XDG_CACHE_HOME", dir.path());
            for key in [
                "EMBEDDING_URL",
                "EMBEDDING_MODEL",
                "EMBEDDING_DIM",
                "EMBEDDING_API_KEY",
                "EMBEDDING_PROVIDER",
                "EMBEDDING_QUERY_PREFIX",
                "EMBEDDING_DOCUMENT_PREFIX",
                "EMBEDDING_MAX_INPUT_TOKENS",
                "EMBEDDING_TOKENIZER_FILE",
                "EMBEDDING_TOKENIZER_SHA256",
                "EMBEDDING_MAX_REQUEST_BYTES",
                "BSL_PLATFORM_HELP_CORPUS",
            ] {
                if key == "BSL_PLATFORM_HELP_CORPUS" && cfg!(corpus_contract) {
                    continue;
                }
                std::env::remove_var(key);
            }
        }
        dir
    });
    dir.path()
}

struct Session {
    client: Client,
    state: SharedState,
}

impl std::ops::Deref for Session {
    type Target = Client;

    fn deref(&self) -> &Client {
        &self.client
    }
}

impl Session {
    async fn cancel(self) -> Result<(), ()> {
        let Session { client, state } = self;
        let result = client.cancel().await;
        state.shutdown();
        result.map(|_| ()).map_err(|_| ())
    }
}

async fn session(root: &Path) -> Session {
    let _ = isolated_cache_home();
    let state = SharedState::lite(root.to_path_buf(), bsl_platform::ProcessPlatform::instance())
        .expect("lite state");
    state.wait_for_initialization();
    let server = McpServer::new(McpProfile::Lite, state.clone());
    let (client_io, server_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    Session { client: ().serve(client_io).await.expect("session initialized"), state }
}

async fn call(
    client: &Client,
    tool: &'static str,
    arguments: Value,
) -> Result<rmcp::model::CallToolResult, ServiceError> {
    let arguments: Map<String, Value> = arguments.as_object().unwrap().clone();
    client.call_tool(CallToolRequestParams::new(tool).with_arguments(arguments)).await
}

fn error_code(error: ServiceError) -> (i32, String) {
    match error {
        ServiceError::McpError(error) => (error.code.0, error.message.to_string()),
        other => panic!("expected an MCP error, got {other:?}"),
    }
}

async fn diagnostics(client: &Client, arguments: Value) -> Value {
    let result = call(client, "diagnostics", arguments).await.expect("diagnostics call");
    let body = result.structured_content.expect("structured diagnostics response");
    assert_ne!(body["status"], "loading", "lite resident must be ready deterministically: {body}");
    body
}

fn findings_codes(body: &Value) -> Vec<String> {
    body["result"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("findings in {body}"))
        .iter()
        .map(|finding| finding["code"].as_str().unwrap().to_owned())
        .collect()
}

fn tool_from_list(tools: &[rmcp::model::Tool], name: &str) -> rmcp::model::Tool {
    tools.iter().find(|tool| tool.name == name).unwrap_or_else(|| panic!("no {name}")).clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lite_wire_surface_contract_and_refusals() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path());
    let client = session(dir.path()).await;

    let tools = client.list_tools(Default::default()).await.expect("tools/list").tools;
    let mut names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    names.sort();
    assert_eq!(names, ["diagnostics", "search", "syntax_help"]);

    let resources = client.list_resources(None).await.expect("resources/list").resources;
    let uris: Vec<&str> = resources.iter().map(|resource| resource.uri.as_str()).collect();
    assert_eq!(uris, [contract::CONTRACT_URI, "bsl-analyzer://platform-help"]);

    let read_contract = client
        .read_resource(ReadResourceRequestParams::new(contract::CONTRACT_URI))
        .await
        .expect("contract resource");
    let [ResourceContents::TextResourceContents { text, .. }] = &read_contract.contents[..] else {
        panic!("expected one contract text");
    };
    let doc: Value = serde_json::from_str(text).unwrap();
    assert_eq!(doc["contract_version"], "3.18");
    let lite = &doc["mcp"]["profiles"]["lite"];
    let lite_diag = lite["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "diagnostics")
        .unwrap();
    let actions: Vec<&str> = lite_diag["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["name"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["catalog", "schema", "status", "file", "snippet"]);
    let lite_search =
        lite["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "search").unwrap();
    let search_actions: Vec<&str> = lite_search["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["name"].as_str().unwrap())
        .collect();
    assert_eq!(search_actions, ["find_docs", "search_docs", "status", "list_platform"]);
    assert_eq!(lite_search["output_schema_version"], "7");
    assert_eq!(lite_diag["output_schema_version"], "21");

    let read_help = client
        .read_resource(ReadResourceRequestParams::new("bsl-analyzer://platform-help"))
        .await
        .expect("platform-help resource");
    let [ResourceContents::TextResourceContents { text, mime_type, .. }] = &read_help.contents[..]
    else {
        panic!("expected one platform-help text");
    };
    assert_eq!(mime_type.as_deref(), Some("application/json"));
    let help: Value = serde_json::from_str(text).unwrap();
    for key in ["source", "version", "path", "digest", "reason"] {
        assert!(help.get(key).is_some(), "platform-help omits {key}: {help}");
    }

    // Input projection: lite actions only, no max_files, non-null path/code per action.
    let diag_tool = tool_from_list(&tools, "diagnostics");
    let input = Value::Object(diag_tool.input_schema.as_ref().clone());
    assert!(!input.to_string().contains("max_files"));
    assert!(input["properties"].get("max_files").is_none());
    assert!(!input.to_string().contains("sweep"));
    assert_eq!(
        input["properties"]["action"]["enum"],
        json!(["catalog", "schema", "status", "file", "snippet"])
    );
    let validator = jsonschema::validator_for(&input).unwrap();
    assert!(validator.is_valid(&json!({"action": "status"})));
    assert!(validator
        .is_valid(&json!({"action": "file", "path": "CommonModules/Чистый/Ext/Module.bsl"})));
    assert!(validator.is_valid(&json!({"action": "snippet", "code": "А = 1;"})));
    for bad in [
        json!({"action": "workspace"}),
        json!({"action": "file"}),
        json!({"action": "file", "path": null}),
        json!({"action": "file", "path": 1}),
        json!({"action": "snippet"}),
        json!({"action": "snippet", "code": null}),
    ] {
        assert!(!validator.is_valid(&bad), "lite input schema accepted {bad}");
    }

    // Unknown tools and forbidden actions fail before any service runs.
    for tool in ["graph", "metadata", "references", "its_help", "outline"] {
        let (code, _) = error_code(call(&client, tool, json!({})).await.expect_err("hidden tool"));
        assert_eq!(code, -32602, "tool {tool} must be unknown");
    }
    for arguments in [
        json!({"action": "workspace"}),
        json!({"action": "workspace", "max_files": 1}),
        json!({"action": "file", "path": "CommonModules/Чистый/Ext/Module.bsl", "max_files": null}),
    ] {
        let (code, _) =
            error_code(call(&client, "diagnostics", arguments).await.expect_err("refused"));
        assert_eq!(code, -32602);
    }
    let (code, message) = error_code(
        call(&client, "diagnostics", json!({"action": 5}))
            .await
            .expect_err("non-string action refused"),
    );
    assert_eq!(code, -32602);
    assert!(message.contains("invalid type"), "{message}");
    let (code, message) = error_code(
        call(&client, "search", json!({"action": "search_code", "query": "x"}))
            .await
            .expect_err("search_code refused"),
    );
    assert_eq!(code, -32602);
    let advertised = message.split("expected one of").nth(1).unwrap_or("");
    assert!(
        advertised.contains("find_docs") && !advertised.contains("search_code"),
        "lite must not advertise a code action: {message}"
    );

    // The lite self-description drops sweep, ownership and code-index hints.
    let schema = diagnostics(&client, json!({"action": "schema"})).await;
    assert_eq!(schema["actions"], json!(["catalog", "schema", "status", "file", "snippet"]));
    assert!(schema.get("workspace_params").is_none());
    assert!(schema.get("workspace_result").is_none());
    assert!(schema["status_result"].get("owns_caches").is_none());
    assert!(!schema.to_string().contains("graph callers"));

    // Search status names lite and documents only; no workspace overlay statistics.
    let status = call(&client, "search", json!({"action": "status"})).await.expect("search status");
    let body = status.structured_content.as_ref().expect("structured status");
    assert_eq!(body["profile"], "lite");
    assert_eq!(body["action"], "status");
    assert_eq!(body["schema_version"], "4");
    let text = status.content[0].as_text().expect("status text").text.as_str();
    assert!(!text.contains("working tree"), "{text}");
    assert!(!text.contains("overlay"), "{text}");
    assert!(!text.contains("Collections: code"), "{text}");
    assert!(!text.contains("(code:"), "{text}");

    let docs =
        call(&client, "search", json!({"action": "find_docs", "query": "Массив", "limit": 2}))
            .await
            .expect("find_docs");
    assert!(docs.structured_content.is_some());
    let list = call(
        &client,
        "search",
        json!({"action": "list_platform", "kind": "type", "name": "Массив"}),
    )
    .await
    .expect("list_platform");
    assert_eq!(list.structured_content.as_ref().unwrap()["action"], "list_platform");
    let help_card =
        call(&client, "syntax_help", json!({"name": "Массив"})).await.expect("syntax_help");
    assert_eq!(help_card.structured_content.as_ref().unwrap()["schema_version"], "3");

    // Every published lite search/diagnostics result validates against its output schema.
    let search_schema = Value::Object(
        tool_from_list(&tools, "search")
            .output_schema
            .expect("search output schema")
            .as_ref()
            .clone(),
    );
    let search_validator = jsonschema::validator_for(&search_schema).unwrap();
    for body in [body.clone(), docs.structured_content.unwrap(), list.structured_content.unwrap()] {
        assert!(search_validator.is_valid(&body), "search output schema rejected {body}");
    }
    let diag_schema = Value::Object(
        tool_from_list(&tools, "diagnostics")
            .output_schema
            .expect("diagnostics output schema")
            .as_ref()
            .clone(),
    );
    let diag_validator = jsonschema::validator_for(&diag_schema).unwrap();
    assert!(diag_validator.is_valid(&schema));

    client.cancel().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lite_diagnostics_are_selected_file_only_and_fresh_without_a_scan_window() {
    let dir = stdx::test_temp::tempdir().unwrap();
    project(dir.path());
    let client = session(dir.path()).await;

    let clean = "CommonModules/Чистый/Ext/Module.bsl";
    let neighbor = "CommonModules/Сосед/Ext/Module.bsl";

    let clean_body =
        diagnostics(&client, json!({"action": "file", "path": clean, "min_severity": "hint"}))
            .await;
    assert!(!findings_codes(&clean_body).contains(&"ParseError".to_owned()), "{clean_body}");

    let neighbor_body =
        diagnostics(&client, json!({"action": "file", "path": neighbor, "min_severity": "hint"}))
            .await;
    assert!(findings_codes(&neighbor_body).contains(&"ParseError".to_owned()), "{neighbor_body}");

    // Snippet ranges belong to the snippet; the clean host stays clean after the overlay.
    let snippet = diagnostics(
        &client,
        json!({"action": "snippet", "code": "Процедура Плохая(\n", "path": clean, "min_severity": "hint"}),
    )
    .await;
    assert_eq!(snippet["action"], "snippet");
    let parse = snippet["result"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "ParseError")
        .unwrap_or_else(|| panic!("no ParseError in {snippet}"));
    assert!(parse.get("location").is_none());
    assert!(parse.get("graph_id").is_none());
    let clean_after =
        diagnostics(&client, json!({"action": "file", "path": clean, "min_severity": "hint"}))
            .await;
    assert!(
        !findings_codes(&clean_after).contains(&"ParseError".to_owned()),
        "snippet overlay must not alter the host: {clean_after}"
    );

    // Repeated reads of an unchanged file keep the same result and generation.
    let again =
        diagnostics(&client, json!({"action": "file", "path": clean, "min_severity": "hint"}))
            .await;
    assert_eq!(
        clean_after["freshness"]["revision"], again["freshness"]["revision"],
        "an unchanged repeat must reuse the resident generation"
    );
    assert_eq!(clean_after["result"]["result_id"], again["result"]["result_id"]);

    // An edit is observed on the very next call, inside any throttle window the server may
    // have warmed, and fixing it clears the diagnostic just as quickly.
    let rev_before = again["freshness"]["revision"].as_u64().unwrap();
    write(dir.path(), clean, "&НаСервере\nПроцедура Чистая( Экспорт\n");
    let broken =
        diagnostics(&client, json!({"action": "file", "path": clean, "min_severity": "hint"}))
            .await;
    assert!(findings_codes(&broken).contains(&"ParseError".to_owned()), "{broken}");
    assert!(broken["freshness"]["revision"].as_u64().unwrap() > rev_before);

    let rev_broken = broken["freshness"]["revision"].as_u64().unwrap();
    let fixed_text = "&НаСервере\nПроцедура Чистая() Экспорт\n    А = 1;\nКонецПроцедуры\n";
    write(dir.path(), clean, fixed_text);
    let fixed =
        diagnostics(&client, json!({"action": "file", "path": clean, "min_severity": "hint"}))
            .await;
    assert!(!findings_codes(&fixed).contains(&"ParseError".to_owned()), "{fixed}");
    assert!(fixed["freshness"]["revision"].as_u64().unwrap() > rev_broken);
    assert_eq!(std::fs::read_to_string(dir.path().join(clean)).unwrap(), fixed_text);

    client.cancel().await.ok();
}

fn write_cf_module(root: &Path, name: &str, body: &str) {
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

fn cfe_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = stdx::test_temp::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let extension = dir.path().join("outside-ext");
    for (root, name) in [(&workspace, "Конфа"), (&extension, "Расш")] {
        std::fs::create_dir_all(root).unwrap();
        write(
            root,
            "Configuration.xml",
            &format!("<Configuration><Name>{name}</Name></Configuration>"),
        );
    }
    write_cf_module(
        &workspace,
        "Общий",
        "&НаСервере\n\
         Функция Базовый() Экспорт\n    Возврат 1;\nКонецФункции\n\n\
         Функция Изменяемая() Экспорт\n    Возврат 2;\nКонецФункции\n",
    );
    write_cf_module(
        &extension,
        "Общий",
        "&НаСервере\n\
         Процедура Проверка() Экспорт\n    Базовый();\n    Выдуманный();\nКонецПроцедуры\n\n\
         &ИзменениеИКонтроль(\"Изменяемая\")\n\
         Функция Расш1_Изменяемая() Экспорт\n\
         #Вставка\n    Базовый();\n#КонецВставки\n    Возврат 2;\nКонецФункции\n",
    );
    write(
        &workspace,
        "bsl-analyzer.toml",
        &format!(
            "[source]\nroot = \".\"\nextensions = [{{ name = \"a\", path = {:?}, scope = \"InfoBase\" }}]\n",
            extension
        ),
    );
    (dir, workspace, extension)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lite_cfe_semantics_match_workspace_for_the_same_roots() {
    let (dir, workspace, extension) = cfe_fixture();
    let project = mcp_server::project::at(&workspace).expect("project parses");
    let (roots, _rejected) = mcp_server::project::workspace_roots(&project, &[]);
    let ext_file = extension.join("CommonModules/Общий/Ext/Module.bsl");
    let canonical = ext_file.canonicalize().unwrap();
    let root_id = roots.root_of(&ext_file, &canonical).expect("extension root").root_id.clone();

    let lite = session(&workspace).await;
    let args = json!({
        "action": "file",
        "path": "CommonModules/Общий/Ext/Module.bsl",
        "root_id": root_id,
        "min_severity": "hint",
    });
    let lite_body = diagnostics(&lite, args.clone()).await;
    let lite_findings = lite_body["result"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("lite findings in {lite_body}"))
        .clone();
    let unresolved: Vec<(u64, String)> = lite_findings
        .iter()
        .filter(|finding| finding["code"] == "UnresolvedBareCall")
        .map(|finding| {
            (
                finding["range"]["start_line"].as_u64().unwrap(),
                finding["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        unresolved.iter().any(|(line, _)| *line == 3),
        "the invented call must be unresolved: {lite_body}"
    );
    assert!(
        !unresolved.iter().any(|(line, _)| *line == 2 || *line == 9),
        "exported CF method must resolve in the extension, including inside the insertion: {lite_body}"
    );
    let some_finding = lite_findings.first().expect("fixture produces findings");
    assert_eq!(some_finding["location"]["root_id"], root_id, "{lite_body}");
    assert!(some_finding["location"]["path"]
        .as_str()
        .is_some_and(|p| p.ends_with("CommonModules/Общий/Ext/Module.bsl")));
    lite.cancel().await.ok();

    // The workspace profile over the same roots answers with the same unresolved set.
    let project = mcp_server::project::at(&workspace).expect("project parses");
    let cache_dir = dir.path().join("cache");
    let layout =
        mcp_server::WorkspaceCacheLayout::for_project(&project, Some(&cache_dir), &workspace, None)
            .unwrap();
    let state = SharedState::workspace_with_cache(
        workspace.clone(),
        layout,
        bsl_platform::ProcessPlatform::instance(),
    )
    .expect("workspace");
    state.wait_for_initialization();
    let stop_state = state.clone();
    let server = McpServer::new(McpProfile::Workspace, state);
    let (client_io, server_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    let workspace_client = ().serve(client_io).await.expect("workspace session");
    let workspace_body = diagnostics(&workspace_client, args).await;
    let workspace_unresolved: Vec<u64> = workspace_body["result"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("workspace findings in {workspace_body}"))
        .iter()
        .filter(|finding| finding["code"] == "UnresolvedBareCall")
        .map(|finding| finding["range"]["start_line"].as_u64().unwrap())
        .collect();
    assert_eq!(
        unresolved.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        workspace_unresolved,
        "lite and workspace must agree on CFE resolution"
    );
    workspace_client.cancel().await.ok();
    stop_state.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_accepts_explicit_source_root_inside_legacy_build_directory() {
    let dir = stdx::test_temp::tempdir().unwrap();
    write(dir.path(), "bsl-analyzer.toml", "[source]\nroot = \".build/cf\"\n");
    write(
        dir.path(),
        ".build/cf/Configuration.xml",
        "<Configuration><Name>Test</Name></Configuration>",
    );
    write(
        dir.path(),
        ".build/cf/CommonModules/Модуль.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?><MetaDataObject><CommonModule uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Модуль</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>"#,
    );
    write(dir.path(), ".build/cf/CommonModules/Модуль/Ext/Module.bsl", "Процедура П( Экспорт\n");
    let client = session(dir.path()).await;
    let body = diagnostics(
        &client,
        json!({"action": "file", "path": ".build/cf/CommonModules/Модуль/Ext/Module.bsl", "min_severity": "hint"}),
    )
    .await;
    assert!(
        findings_codes(&body).contains(&"ParseError".to_owned()),
        "the explicit .build root must be analyzed, not answered loading: {body}"
    );
    assert_eq!(body["freshness"]["stale"], false, "{body}");
    client.cancel().await.ok();
}

/// A rename or return of an exported CF module method must reach the untouched CFE
/// on the very next lite read, without waiting for any scan window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_cf_export_rename_and_return_are_visible_immediately() {
    let (_dir, workspace, extension) = cfe_fixture();
    let project = mcp_server::project::at(&workspace).expect("project parses");
    let (roots, _rejected) = mcp_server::project::workspace_roots(&project, &[]);
    let ext_file = extension.join("CommonModules/Общий/Ext/Module.bsl");
    let canonical = ext_file.canonicalize().unwrap();
    let root_id = roots.root_of(&ext_file, &canonical).expect("extension root").root_id.clone();
    let client = session(&workspace).await;
    let args = json!({
        "action": "file",
        "path": "CommonModules/Общий/Ext/Module.bsl",
        "root_id": root_id,
        "min_severity": "hint",
    });
    let unresolved_lines = |body: &Value| -> Vec<u64> {
        body["result"]["findings"]
            .as_array()
            .unwrap_or_else(|| panic!("findings in {body}"))
            .iter()
            .filter(|finding| finding["code"] == "UnresolvedBareCall")
            .map(|finding| finding["range"]["start_line"].as_u64().unwrap())
            .collect()
    };
    let initial = diagnostics(&client, args.clone()).await;
    assert_eq!(
        unresolved_lines(&initial),
        vec![3],
        "control: only the invented call is unresolved"
    );

    // Rename the exported CF method: the untouched CFE loses both calls to the old name.
    write_cf_module(
        &workspace,
        "Общий",
        "&НаСервере\nФункция Переименованный() Экспорт\n    Возврат 1;\nКонецФункции\n\n         Функция Изменяемая() Экспорт\n    Возврат 2;\nКонецФункции\n",
    );
    let renamed = diagnostics(&client, args.clone()).await;
    assert_eq!(
        unresolved_lines(&renamed),
        vec![2, 3, 9],
        "the rename must be visible on the next untouched CFE read: {renamed}"
    );

    // Return the exported names: both the renamed base call and the invented call resolve.
    write_cf_module(
        &workspace,
        "Общий",
        "&НаСервере\nФункция Базовый() Экспорт\n    Возврат 1;\nКонецФункции\n\n         Процедура Выдуманный() Экспорт\nКонецПроцедуры\n\n         Функция Изменяемая() Экспорт\n    Возврат 2;\nКонецФункции\n",
    );
    let returned = diagnostics(&client, args).await;
    assert!(
        unresolved_lines(&returned).is_empty(),
        "returned exports must resolve immediately in the untouched CFE: {returned}"
    );
    client.cancel().await.ok();
}
