//! Incremental freshness and search/graph bridge regressions (U3.1):
//! - transient `Configuration.xml` vanish (e.g. `git switch`) does not kill the MCP session,
//! - symlinked `src/cf` outside the workspace preserves form `graph_id` in `search_code`,
//! - dotted `Module.Method` `search_code` promotes the method definition ahead of call sites,
//! - live incremental edits match a cold workspace build across `graph` and `search_code`.

use std::path::Path;
use std::time::Duration;

use mcp_server::{serve_stream, McpProfile, McpServer, SharedState, ToolGate};
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Value};

use super::common;

type Client = RunningService<RoleClient, ()>;

async fn workspace_client(root: &Path) -> Client {
    let state =
        SharedState::workspace(root.to_path_buf(), bsl_platform::ProcessPlatform::instance())
            .expect("valid workspace project");
    serve_state(state).await
}

async fn workspace_client_with_fresh_cache(root: &Path, cache_base: &Path) -> Client {
    let project = project_model::Project::new(root.to_path_buf()).expect("valid project");
    let cache =
        mcp_server::WorkspaceCacheLayout::for_project(&project, Some(cache_base), root, None)
            .expect("fresh cache layout");
    let state = SharedState::workspace_with_cache(
        root.to_path_buf(),
        cache,
        bsl_platform::ProcessPlatform::instance(),
    )
    .expect("valid workspace");
    serve_state(state).await
}

async fn serve_state(state: SharedState) -> Client {
    let gate = ToolGate::for_launch(McpProfile::Workspace, &["references".to_owned()]);
    let server = McpServer::with_gate(McpProfile::Workspace, state, &gate);
    let (client_io, server_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    ().serve(client_io).await.expect("session initialized")
}

async fn call_tool(client: &Client, name: &'static str, args: Value) -> Value {
    let params = CallToolRequestParams::new(name)
        .with_arguments(args.as_object().expect("args object").clone());
    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    loop {
        match client.call_tool(params.clone()).await {
            Ok(result) => return result.structured_content.expect("structured content"),
            // Live filesystem mutations trigger asynchronous graph replacement whose admission
            // wait can return a transient `graph_busy` under heavy parallel test load.
            Err(rmcp::ServiceError::McpError(err))
                if err.data.as_ref().and_then(|d| d.get("reason")).and_then(Value::as_str)
                    == Some("graph_busy")
                    && deadline.allows() =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("tool call succeeded: {err:?}"),
        }
    }
}

async fn wait_ready(client: &Client) {
    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    loop {
        let g = call_tool(client, "graph", json!({"action": "status"})).await;
        let s = call_tool(client, "search", json!({"action": "status"})).await;
        let d = call_tool(client, "diagnostics", json!({"action": "status"})).await;
        if g["state"] == "ready" && s["state"] == "ready" && d["state"] == "ready" {
            break;
        }
        assert!(
            deadline.allows(),
            "workspace did not become ready: graph={g} search={s} diagnostics={d}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

const DEMO_CONFIG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="10000000-0000-0000-0000-000000000001">
    <Properties><Name>Демо</Name></Properties>
    <ChildObjects>
      <CommonModule>Цены</CommonModule>
      <CommonModule>Запуск</CommonModule>
      <Catalog>Товары</Catalog>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dotted_search_promotes_definition_and_live_edits_survive_transient_config_vanish() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();

    write_file(root, "bsl-analyzer.toml", "[source]\nroot = \"src/cf\"\nextensions = []\n");
    write_file(root, "src/cf/Configuration.xml", DEMO_CONFIG_XML);
    write_file(
        root,
        "src/cf/CommonModules/Цены.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000002">
    <Properties><Name>Цены</Name><Server>true</Server></Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write_file(
        root,
        "src/cf/CommonModules/Цены/Ext/Module.bsl",
        "Функция Рассчитать() Экспорт\n\tВозврат 1;\nКонецФункции\n\nФункция БезВызовов() Экспорт\n\tВозврат 2;\nКонецФункции\n",
    );
    write_file(
        root,
        "src/cf/CommonModules/Запуск.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000003">
    <Properties><Name>Запуск</Name><Server>true</Server></Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write_file(
        root,
        "src/cf/CommonModules/Запуск/Ext/Module.bsl",
        "Процедура Прямо() Экспорт\n\tСумма = Цены.Рассчитать();\n\tСообщить(Сумма);\nКонецПроцедуры\n",
    );
    write_file(
        root,
        "src/cf/Catalogs/Товары.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Catalog uuid="10000000-0000-0000-0000-000000000004">
    <Properties><Name>Товары</Name></Properties>
  </Catalog>
</MetaDataObject>"#,
    );
    write_file(
        root,
        "src/cf/Catalogs/Товары/Ext/ManagerModule.bsl",
        "Функция НайтиПоАртикулу(Артикул) Экспорт\n\tВозврат Неопределено;\nКонецФункции\n",
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    // 1. Dotted `Module.Method` search promotes the definition first, followed by call sites.
    let dotted = call_tool(
        &client,
        "search",
        json!({"action": "search_code", "query": "Цены.Рассчитать", "limit": 10}),
    )
    .await;
    let hits = dotted["hits"].as_array().expect("hits array");
    assert!(hits.len() >= 2, "expected definition + call site: {dotted}");
    assert_eq!(hits[0]["symbol"], "Рассчитать", "definition must rank first: {dotted}");
    assert_eq!(hits[0]["graph_id"], "method/common/Цены/Рассчитать");
    assert!(
        hits.iter().skip(1).any(|h| h["symbol"] == "Прямо"),
        "call site must still appear after definition: {dotted}"
    );

    // 2. Dotted query with zero call sites still finds the definition.
    let uncalled = call_tool(
        &client,
        "search",
        json!({"action": "search_code", "query": "Цены.БезВызовов", "limit": 5}),
    )
    .await;
    assert_eq!(uncalled["hits"][0]["graph_id"], "method/common/Цены/БезВызовов", "{uncalled}");

    // 3. 3-part `<Kind>.<Object>.<Method>` query finds manager method definition.
    let manager = call_tool(
        &client,
        "search",
        json!({"action": "search_code", "query": "Справочники.Товары.НайтиПоАртикулу", "limit": 5}),
    )
    .await;
    assert_eq!(
        manager["hits"][0]["graph_id"], "method/manager/Catalog/Товары/НайтиПоАртикулу",
        "{manager}"
    );

    // 4. Transient vanish of `Configuration.xml` (~80 ms, like `git switch`) keeps the session alive.
    let cfg_path = root.join("src/cf/Configuration.xml");
    std::fs::remove_file(&cfg_path).expect("unlink Configuration.xml");
    tokio::time::sleep(Duration::from_millis(80)).await;
    std::fs::write(&cfg_path, DEMO_CONFIG_XML).expect("restore Configuration.xml");
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 5. Differential freshness gate: edit `Запуск` to call `Цены.БезВызовов()` instead of
    //    `Цены.Рассчитать()` and verify the live server stays alive and matches a cold server.
    write_file(
        root,
        "src/cf/CommonModules/Запуск/Ext/Module.bsl",
        "Процедура Прямо() Экспорт\n\tСумма = Цены.БезВызовов();\n\tСообщить(Сумма);\nКонецПроцедуры\n",
    );

    let edge_targets = |res: &Value| -> Vec<String> {
        let mut v: Vec<String> = res["result"]["edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["to"].as_str().map(str::to_owned))
            .collect();
        v.sort();
        v
    };

    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    let live_callees = loop {
        let res = call_tool(
            &client,
            "graph",
            json!({"action": "callees", "id": "method/common/Запуск/Прямо"}),
        )
        .await;
        let targets = edge_targets(&res);
        if targets.iter().any(|id| id == "method/common/Цены/БезВызовов")
            && !targets.iter().any(|id| id == "method/common/Цены/Рассчитать")
            && res["freshness"]["stale"] == false
        {
            break targets;
        }
        assert!(deadline.allows(), "live graph did not catch up after edit: {res}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    let live_search = loop {
        let res = call_tool(
            &client,
            "search",
            json!({"action": "search_code", "query": "Цены.БезВызовов", "limit": 10}),
        )
        .await;
        let syms: Vec<String> = res["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["symbol"].as_str().map(str::to_owned))
            .collect();
        if syms.first().map(String::as_str) == Some("БезВызовов")
            && syms.iter().any(|s| s == "Прямо")
        {
            break syms;
        }
        assert!(deadline.allows(), "live search_code did not catch up after edit: {res}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    let _ = client.cancel().await;

    // Compare against an independent cold server using an isolated empty cache directory.
    let cold_cache_dir = stdx::test_temp::tempdir().expect("isolated cold cache");
    let cold_client = workspace_client_with_fresh_cache(root, cold_cache_dir.path()).await;
    wait_ready(&cold_client).await;
    let cold_res = call_tool(
        &cold_client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/Прямо"}),
    )
    .await;
    let cold_callees = edge_targets(&cold_res);
    assert_eq!(
        live_callees, cold_callees,
        "live incremental graph must match independent cold build after edit"
    );
    let cold_search_res = call_tool(
        &cold_client,
        "search",
        json!({"action": "search_code", "query": "Цены.БезВызовов", "limit": 10}),
    )
    .await;
    let cold_search: Vec<String> = cold_search_res["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| h["symbol"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        live_search, cold_search,
        "live incremental search_code must match independent cold build after edit"
    );
    let _ = cold_client.cancel().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn symlinked_source_root_keeps_form_graph_id_in_search_code() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let proj = dir.path().join("proj");
    let cf_files = dir.path().join("cf-files");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::create_dir_all(&cf_files).unwrap();

    write_file(&proj, "bsl-analyzer.toml", "[source]\nroot = \"src/cf\"\nextensions = []\n");
    write_file(
        &cf_files,
        "Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="20000000-0000-0000-0000-000000000001">
    <Properties><Name>Демо</Name></Properties>
    <ChildObjects><Catalog>Товары</Catalog></ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write_file(
        &cf_files,
        "Catalogs/Товары.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Catalog uuid="20000000-0000-0000-0000-000000000002">
    <Properties><Name>Товары</Name></Properties>
    <ChildObjects><Form>ФормаЭлемента</Form></ChildObjects>
  </Catalog>
</MetaDataObject>"#,
    );
    write_file(
        &cf_files,
        "Catalogs/Товары/Forms/ФормаЭлемента.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Form uuid="20000000-0000-0000-0000-000000000003">
    <Properties><Name>ФормаЭлемента</Name><FormType>Managed</FormType></Properties>
  </Form>
</MetaDataObject>"#,
    );
    write_file(
        &cf_files,
        "Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
        "&НаКлиенте\nПроцедура ПересчитатьСкидку(Команда)\n\tОбновитьИтогСкидки();\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура ОбновитьИтогСкидки()\nКонецПроцедуры\n",
    );
    std::os::unix::fs::symlink(&cf_files, proj.join("src/cf")).unwrap();

    let client = workspace_client(&proj).await;
    wait_ready(&client).await;

    let search = call_tool(
        &client,
        "search",
        json!({"action": "search_code", "query": "ОбновитьИтогСкидки", "limit": 10}),
    )
    .await;
    let hits = search["hits"].as_array().expect("hits array");
    let hit = hits
        .iter()
        .find(|h| h["symbol"] == "ОбновитьИтогСкидки")
        .unwrap_or_else(|| panic!("missing form method hit: {search}"));
    let expected_id =
        "method/file/src/cf/Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl::ОбновитьИтогСкидки";
    assert_eq!(
        hit["graph_id"], expected_id,
        "form hit must keep graph_id through symlink: {search}"
    );

    // Round-trip: the graph itself must resolve the exact `graph_id` returned by `search_code`.
    let node = call_tool(&client, "graph", json!({"action": "node", "id": expected_id})).await;
    assert_eq!(
        node["result"]["node"]["id"], expected_id,
        "graph node must resolve minted graph_id: {node}"
    );

    // Edit the form module body through the symlink and verify incremental patch keeps the
    // exact same walked `method/file/src/cf/...` graph_id instead of degrading to basename.
    let rev_before = node["revision"].as_u64().unwrap_or(0);
    write_file(
        &cf_files,
        "Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
        "&НаКлиенте\nПроцедура ПересчитатьСкидку(Команда)\n\tОбновитьИтогСкидки();\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура ОбновитьИтогСкидки()\n\tИтог = 1;\nКонецПроцедуры\n",
    );
    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    loop {
        let after = call_tool(&client, "graph", json!({"action": "node", "id": expected_id})).await;
        if after["revision"].as_u64().unwrap_or(0) > rev_before
            && after["freshness"]["stale"] == false
        {
            assert_eq!(
                after["result"]["node"]["id"], expected_id,
                "incremental patch through symlink must preserve walked graph_id: {after}"
            );
            break;
        }
        assert!(deadline.allows(), "graph did not refresh after symlink form edit: {after}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = client.cancel().await;
}

/// Multi-step Incremental Differential Gate (U3.2):
/// mutates a mini-configuration with a scoped extension across method edits, newly-added
/// unreadable common module bodies, healing to readable BSL, and removal, asserting that
/// live `graph` + `diagnostics` + `search_code` responses match an independent cold server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_differential_gate_base_and_extension_matches_cold_build() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();

    write_file(
        root,
        "bsl-analyzer.toml",
        "[source]\nroot = \"src/cf\"\nextensions = [{ name = \"Расш\", path = \"src/cfe/Расш\", scope = \"InfoBase\" }]\n",
    );
    write_file(
        root,
        "src/cf/Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="30000000-0000-0000-0000-000000000001">
    <Properties><Name>Демо</Name></Properties>
    <ChildObjects>
      <CommonModule>Цены</CommonModule>
      <CommonModule>Запуск</CommonModule>
      <CommonModule>Внешний</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    let cm_xml = |uuid: &str, name: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="{uuid}">
    <Properties><Name>{name}</Name><Server>true</Server></Properties>
  </CommonModule>
</MetaDataObject>"#
        )
    };
    write_file(
        root,
        "src/cf/CommonModules/Цены.xml",
        &cm_xml("30000000-0000-0000-0000-000000000002", "Цены"),
    );
    write_file(
        root,
        "src/cf/CommonModules/Цены/Ext/Module.bsl",
        "&НаСервере\nФункция Базовая() Экспорт\n\tВозврат 1;\nКонецФункции\n",
    );
    write_file(
        root,
        "src/cf/CommonModules/Запуск.xml",
        &cm_xml("30000000-0000-0000-0000-000000000003", "Запуск"),
    );
    write_file(
        root,
        "src/cf/CommonModules/Запуск/Ext/Module.bsl",
        "&НаСервере\nПроцедура Выполнить() Экспорт\n\tА = Цены.Базовая();\n\tВнешний.Вычислить();\nКонецПроцедуры\n",
    );
    write_file(
        root,
        "src/cf/CommonModules/Внешний.xml",
        &cm_xml("30000000-0000-0000-0000-000000000004", "Внешний"),
    );
    // Extension `Расш` with its own module `Доп` calling `Цены.Базовая()`.
    write_file(
        root,
        "src/cfe/Расш/Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="30000000-0000-0000-0000-000000000010">
    <Properties><Name>Расш</Name></Properties>
    <ChildObjects><CommonModule>Доп</CommonModule></ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write_file(
        root,
        "src/cfe/Расш/CommonModules/Доп.xml",
        &cm_xml("30000000-0000-0000-0000-000000000011", "Доп"),
    );
    write_file(
        root,
        "src/cfe/Расш/CommonModules/Доп/Ext/Module.bsl",
        "&НаСервере\nПроцедура ЗапускРасш() Экспорт\n\tА = Цены.Базовая();\nКонецПроцедуры\n",
    );

    let live = workspace_client(root).await;
    wait_ready(&live).await;

    let callees_of = |res: &Value| -> Vec<String> {
        let mut out: Vec<String> = res["result"]["edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["to"].as_str().map(str::to_owned))
            .collect();
        out.sort();
        out
    };
    let diagnostic_codes = |res: &Value| -> Vec<String> {
        let findings = res["result"]["findings"]
            .as_array()
            .unwrap_or_else(|| panic!("expected diagnostics result.findings array, got: {res}"));
        let mut codes: Vec<String> =
            findings.iter().map(|f| f["code"].as_str().expect("finding code").to_owned()).collect();
        codes.sort();
        codes
    };
    let unresolved_codes = |res: &Value| -> usize {
        diagnostic_codes(res).into_iter().filter(|code| code == "UnresolvedMethodCall").count()
    };

    // Step 1: Add `Внешний/Ext/Module.bsl` ALREADY unreadable (`[0xff, 0xfe]`) — wait until
    // diagnostics actually records the unreadable file, then verify it does not trigger a
    // false `UnresolvedMethodCall` in `Запуск`.
    let ext_body = root.join("src/cf/CommonModules/Внешний/Ext/Module.bsl");
    std::fs::create_dir_all(ext_body.parent().unwrap()).unwrap();
    std::fs::write(&ext_body, [0xff, 0xfe]).unwrap();
    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    loop {
        let status = call_tool(&live, "diagnostics", json!({"action": "status"})).await;
        if status["state"] == "ready" && status["unread_files"].as_u64().is_some_and(|n| n >= 1) {
            break;
        }
        assert!(deadline.allows(), "live diagnostics did not register unreadable add: {status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let diag_while_unreadable = call_tool(
        &live,
        "diagnostics",
        json!({"action": "file", "path": "src/cf/CommonModules/Запуск/Ext/Module.bsl"}),
    )
    .await;
    assert_eq!(
        unresolved_codes(&diag_while_unreadable),
        0,
        "live diagnostics blamed caller for unreadable add: {diag_while_unreadable}"
    );

    // Step 2: Heal `Внешний/Ext/Module.bsl` to readable BSL and edit extension `Доп` to call
    // `Внешний.Вычислить()` as well.
    write_file(
        root,
        "src/cf/CommonModules/Внешний/Ext/Module.bsl",
        "&НаСервере\nПроцедура Вычислить() Экспорт\nКонецПроцедуры\n",
    );
    write_file(
        root,
        "src/cfe/Расш/CommonModules/Доп/Ext/Module.bsl",
        "&НаСервере\nПроцедура ЗапускРасш() Экспорт\n\tА = Цены.Базовая();\n\tВнешний.Вычислить();\nКонецПроцедуры\n",
    );

    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    let (live_base_callees, live_ext_callees) = loop {
        let base_g = call_tool(
            &live,
            "graph",
            json!({"action": "callees", "id": "method/common/Запуск/Выполнить"}),
        )
        .await;
        let ext_g = call_tool(
            &live,
            "graph",
            json!({"action": "callees", "id": "method/ext/Расш/common/Доп/ЗапускРасш"}),
        )
        .await;
        let b = callees_of(&base_g);
        let e = callees_of(&ext_g);
        if base_g["freshness"]["stale"] == false
            && ext_g["freshness"]["stale"] == false
            && b.iter().any(|id| id == "method/common/Внешний/Вычислить")
            && e.iter().any(|id| id == "method/common/Внешний/Вычислить")
        {
            break (b, e);
        }
        assert!(deadline.allows(), "live graph did not catch up after heal+edit: {base_g} {ext_g}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    loop {
        let status = call_tool(&live, "diagnostics", json!({"action": "status"})).await;
        if status["state"] == "ready" && status["unread_files"] == 0 {
            break;
        }
        assert!(deadline.allows(), "live diagnostics did not heal unreadable file: {status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let live_diag = call_tool(
        &live,
        "diagnostics",
        json!({"action": "file", "path": "src/cf/CommonModules/Запуск/Ext/Module.bsl"}),
    )
    .await;
    assert_eq!(
        unresolved_codes(&live_diag),
        0,
        "live diagnostics unexpectedly reported unresolved call after heal: {live_diag}"
    );
    let live_search = loop {
        let s = call_tool(
            &live,
            "search",
            json!({"action": "search_code", "query": "Внешний.Вычислить", "limit": 10}),
        )
        .await;
        let ids: Vec<String> = s["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["graph_id"].as_str().map(str::to_owned))
            .collect();
        if ids.first().map(String::as_str) == Some("method/common/Внешний/Вычислить")
            && ids.iter().any(|id| id == "method/ext/Расш/common/Доп/ЗапускРасш")
        {
            break ids;
        }
        assert!(deadline.allows(), "live search did not catch up after heal+edit: {s}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let _ = live.cancel().await;

    // Compare live incremental answers against an independent cold workspace build.
    let cold_cache = stdx::test_temp::tempdir().expect("isolated cold cache");
    let cold = workspace_client_with_fresh_cache(root, cold_cache.path()).await;
    wait_ready(&cold).await;
    let cold_base = callees_of(
        &call_tool(
            &cold,
            "graph",
            json!({"action": "callees", "id": "method/common/Запуск/Выполнить"}),
        )
        .await,
    );
    let cold_ext = callees_of(
        &call_tool(
            &cold,
            "graph",
            json!({"action": "callees", "id": "method/ext/Расш/common/Доп/ЗапускРасш"}),
        )
        .await,
    );
    let cold_diag = call_tool(
        &cold,
        "diagnostics",
        json!({"action": "file", "path": "src/cf/CommonModules/Запуск/Ext/Module.bsl"}),
    )
    .await;
    let cold_search: Vec<String> = call_tool(
        &cold,
        "search",
        json!({"action": "search_code", "query": "Внешний.Вычислить", "limit": 10}),
    )
    .await["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| h["graph_id"].as_str().map(str::to_owned))
        .collect();
    let _ = cold.cancel().await;

    assert_eq!(live_base_callees, cold_base, "base graph callees must equal cold build");
    assert_eq!(live_ext_callees, cold_ext, "extension graph callees must equal cold build");
    assert_eq!(
        diagnostic_codes(&live_diag),
        diagnostic_codes(&cold_diag),
        "live diagnostics must equal cold build"
    );
    assert_eq!(live_search, cold_search, "live search hits must equal cold build");
}
