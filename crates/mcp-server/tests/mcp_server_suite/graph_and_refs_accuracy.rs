//! End-to-end MCP accuracy regressions covering:
//! - user-declared document attributes named like another kind's standard attribute (`Document.Код`),
//! - server-side execution dispatch for `Ext/SessionModule.bsl`,
//! - `scheduled_job` graph edges and `symbol_info` usage counts,
//! - common-module receiver shadowing in `graph` and `references`,
//! - variable-bound common-module method references (`ОбщегоНазначения.ОбщийМодуль`),
//! - qualified `<Kind>.<Name>` resolution in `symbol_info` and `graph resolve`.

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
    let gate = ToolGate::for_launch(McpProfile::Workspace, &["references".to_owned()]);
    let server = McpServer::with_gate(McpProfile::Workspace, state, &gate);
    let (client_io, server_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    ().serve(client_io).await.expect("session initialized")
}

async fn call_tool(client: &Client, name: &'static str, args: Value) -> Value {
    client
        .call_tool(
            CallToolRequestParams::new(name)
                .with_arguments(args.as_object().expect("args object").clone()),
        )
        .await
        .expect("tool call succeeded")
        .structured_content
        .expect("structured content")
}

async fn wait_ready(client: &Client) {
    let mut deadline = common::Patience::new(common::STATE_CEILING, Duration::from_millis(100));
    loop {
        let g = call_tool(client, "graph", json!({"action": "status"})).await;
        let m = call_tool(client, "metadata", json!({"action": "info"})).await;
        if g["state"] == "ready" && m["status"] != "loading" {
            break;
        }
        assert!(deadline.allows(), "workspace did not become ready: graph={g} meta={m}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graph_symbol_info_and_references_accuracy_regressions() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };

    write("bsl-analyzer.toml", "[source]\nroot = \"src/cf\"\nextensions = []\n");
    write(
        "src/cf/Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="10000000-0000-0000-0000-000000000001">
    <Properties><Name>Демо</Name></Properties>
    <ChildObjects>
      <Document>Заказ</Document>
      <CommonModule>ОбщегоНазначения</CommonModule>
      <CommonModule>Цены</CommonModule>
      <CommonModule>Клиенты</CommonModule>
      <Role>Кладовщик</Role>
      <HTTPService>Обмен</HTTPService>
      <ScheduledJob>ОбменДанными</ScheduledJob>
      <ScheduledJob>ПоврежденноеЗадание</ScheduledJob>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );

    write(
        "src/cf/Documents/Заказ.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
  <Document uuid="10000000-0000-0000-0000-000000000010">
    <Properties><Name>Заказ</Name></Properties>
    <ChildObjects>
      <Attribute uuid="10000000-0000-0000-0000-000000000011">
        <Properties>
          <Name>Код</Name>
          <Type><v8:Type>xs:string</v8:Type></Type>
        </Properties>
      </Attribute>
      <TabularSection uuid="10000000-0000-0000-0000-000000000012">
        <Properties><Name>Цены</Name></Properties>
      </TabularSection>
    </ChildObjects>
  </Document>
</MetaDataObject>"#,
    );

    write(
        "src/cf/Documents/Заказ/Ext/ObjectModule.bsl",
        "Процедура СброситьЦены() Экспорт\n\
             Цены.Закрыть();\n\
         КонецПроцедуры\n",
    );

    write(
        "src/cf/Ext/SessionModule.bsl",
        "Процедура УстановкаПараметровСеанса(ТребуемыеПараметры)\n\
             Цены.Пересчитать();\n\
         КонецПроцедуры\n",
    );

    write(
        "src/cf/CommonModules/ОбщегоНазначения.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000020">
    <Properties>
      <Name>ОбщегоНазначения</Name>
      <Server>true</Server>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/ОбщегоНазначения/Ext/Module.bsl",
        "Функция ОбщийМодуль(ИмяМодуля) Экспорт\n    Возврат Неопределено;\nКонецФункции\n",
    );

    write(
        "src/cf/CommonModules/Цены.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000021">
    <Properties>
      <Name>Цены</Name>
      <Server>true</Server>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/Цены/Ext/Module.bsl",
        "Процедура Пересчитать() Экспорт\nКонецПроцедуры\n\n\
         Процедура Закрыть() Экспорт\nКонецПроцедуры\n\n\
         Процедура ВыполнитьОбмен() Экспорт\nКонецПроцедуры\n",
    );

    write(
        "src/cf/CommonModules/Клиенты.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000022">
    <Properties>
      <Name>Клиенты</Name>
      <Server>true</Server>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/Клиенты/Ext/Module.bsl",
        "#Если ТонкийКлиент Тогда\n\
         Перем Цены;\n\
         #КонецЕсли\n\n\
         Процедура ЧерезПеременную() Экспорт\n\
             МодульЦен = ОбщегоНазначения.ОбщийМодуль(\"Цены\");\n\
             МодульЦен.Пересчитать();\n\
         КонецПроцедуры\n\n\
         Процедура СервернаяВетка() Экспорт\n\
         #Если Сервер Тогда\n\
             Цены.Пересчитать();\n\
         #КонецЕсли\n\
         КонецПроцедуры\n\n\
         Процедура ЧужойПараметр(Цены) Экспорт\n\
             Цены.Закрыть();\n\
         КонецПроцедуры\n\n\
         Процедура ЧужаяЛокальная() Экспорт\n\
             Цены = Новый Структура;\n\
             Цены.Закрыть();\n\
         КонецПроцедуры\n",
    );

    write(
        "src/cf/Roles/Кладовщик.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Role uuid="10000000-0000-0000-0000-000000000030">
    <Properties><Name>Кладовщик</Name></Properties>
  </Role>
</MetaDataObject>"#,
    );

    write(
        "src/cf/HTTPServices/Обмен.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <HTTPService uuid="10000000-0000-0000-0000-000000000031">
    <Properties><Name>Обмен</Name><RootURL>exchange</RootURL></Properties>
  </HTTPService>
</MetaDataObject>"#,
    );

    write(
        "src/cf/ScheduledJobs/ОбменДанными.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <ScheduledJob uuid="10000000-0000-0000-0000-000000000032">
    <Properties>
      <Name>ОбменДанными</Name>
      <MethodName>CommonModule.Цены.ВыполнитьОбмен</MethodName>
      <Use>true</Use>
    </Properties>
  </ScheduledJob>
</MetaDataObject>"#,
    );
    write(
        "src/cf/ScheduledJobs/ПоврежденноеЗадание.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <ScheduledJob uuid="10000000-0000-0000-0000-000000000033">
    <Properties>
      <Name>ПоврежденноеЗадание</Name>
      <MethodName>CommonModule.Цены.ВыполнитьОбмен.Лишнее</MethodName>
      <Use>true</Use>
    </Properties>
  </ScheduledJob>
</MetaDataObject>"#,
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    // 1. User-declared document attribute `Код` is kept in catalog contains edges.
    let doc_attrs = call_tool(
        &client,
        "graph",
        json!({"action": "neighbors", "id": "mdo/Document/Заказ", "dir": "out", "edge_kinds": ["contains"]}),
    )
    .await;
    let attr_targets: Vec<&str> = doc_attrs["result"]["edges"]
        .as_array()
        .expect("contains edges")
        .iter()
        .filter_map(|e| e["to"].as_str())
        .collect();
    assert!(
        attr_targets.contains(&"attribute/Document/Заказ/Код"),
        "user-declared Document.Код attribute must appear in graph contains edges: {doc_attrs}"
    );

    // 2. SessionModule has server dispatch and calling a server common module does not cross client→server.
    let session_resolve = call_tool(
        &client,
        "graph",
        json!({"action": "resolve", "query": "УстановкаПараметровСеанса"}),
    )
    .await;
    let session_id = session_resolve["result"]["candidates"]
        .as_array()
        .and_then(|arr| arr.iter().find_map(|c| c["address"]["graph_id"].as_str()))
        .expect("SessionModule method graph_id")
        .to_string();
    let session_node =
        call_tool(&client, "graph", json!({"action": "node", "id": session_id})).await;
    assert_eq!(
        session_node["result"]["node"]["dispatch"],
        json!(["server"]),
        "SessionModule method must have server dispatch: {session_node}"
    );
    let session_callees =
        call_tool(&client, "graph", json!({"action": "callees", "id": session_id})).await;
    let edge = session_callees["result"]["edges"]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["to"] == "method/common/Цены/Пересчитать"))
        .expect("SessionModule -> Цены.Пересчитать edge");
    assert_ne!(
        edge["crosses_client_to_server"],
        json!(true),
        "SessionModule calling a server module must not flag crosses_client_to_server: {edge}"
    );

    // 3. ScheduledJob links to its exported common-module handler and surfaces in symbol_info usages.
    let job_callers = call_tool(
        &client,
        "graph",
        json!({"action": "callers", "id": "method/common/Цены/ВыполнитьОбмен"}),
    )
    .await;
    let job_edges = job_callers["result"]["edges"].as_array().expect("job callers edges");
    assert_eq!(
        job_edges.len(),
        1,
        "only the valid 3-segment scheduled job must link to ВыполнитьОбмен (not 4-segment malformed MethodName): {job_callers}"
    );
    assert_eq!(job_edges[0]["from"], json!("mdo/ScheduledJob/ОбменДанными"));
    assert_eq!(job_edges[0]["kind"], json!("scheduled_job"));

    let handler_info =
        call_tool(&client, "symbol_info", json!({"symbol": "Цены.ВыполнитьОбмен"})).await;
    assert!(
        handler_info["usages"]["count"].as_u64().unwrap_or(0) >= 1,
        "symbol_info usages must count scheduled_job inbound edge: {handler_info}"
    );

    // 4. Shadowed parameter / local variable named like a common module must NOT fabricate
    //    call edges or references to the common module.
    let close_callers = call_tool(
        &client,
        "graph",
        json!({"action": "callers", "id": "method/common/Цены/Закрыть"}),
    )
    .await;
    let close_edges = close_callers["result"]["edges"].as_array().expect("edges");
    assert!(
        close_edges.is_empty(),
        "shadowed parameter/local Цены.Закрыть() must not create a call edge to common module Цены: {close_callers}"
    );
    assert_eq!(
        close_callers["freshness"]["completeness"]["status"],
        json!("partial"),
        "dynamic call on shadowed receiver must keep completeness honest (partial): {close_callers}"
    );

    let close_refs = call_tool(
        &client,
        "references",
        json!({"symbol": "Цены.Закрыть", "include_declaration": false}),
    )
    .await;
    assert_eq!(close_refs["outcome"], "resolved", "{close_refs}");
    let close_ref_items = close_refs["references"].as_array().expect("references array");
    assert!(
        close_ref_items.is_empty(),
        "shadowed parameter/local Цены.Закрыть() must not appear in references for Цены.Закрыть: {close_refs}"
    );

    // 5. Variable bound to ОбщегоНазначения.ОбщийМодуль("Цены") resolves in both graph and references.
    let recalc_refs = call_tool(
        &client,
        "references",
        json!({"symbol": "Цены.Пересчитать", "include_declaration": false}),
    )
    .await;
    assert_eq!(recalc_refs["outcome"], "resolved", "{recalc_refs}");
    let recalc_paths: Vec<&str> = recalc_refs["references"]
        .as_array()
        .expect("recalc references")
        .iter()
        .filter_map(|item| item["location"]["path"].as_str())
        .collect();
    let recalc_client_hits = recalc_paths.iter().filter(|p| p.contains("Клиенты")).count();
    assert_eq!(
        recalc_client_hits, 2,
        "references for Цены.Пересчитать must find both variable-bound call and #Если Сервер call (not shadowed by #Если ТонкийКлиент Перем Цены): {recalc_refs}"
    );

    // 6. Qualified symbol_info for `ОбщийМодуль.Цены` and qualified `graph resolve`.
    let cm_info = call_tool(&client, "symbol_info", json!({"symbol": "ОбщийМодуль.Цены"})).await;
    assert_eq!(
        cm_info["kind"],
        json!("common module"),
        "symbol_info must resolve ОбщийМодуль.Цены: {cm_info}"
    );

    // Bare kind name without dot must not prefix-match metadata objects of that kind.
    let bare_kind =
        call_tool(&client, "graph", json!({"action": "resolve", "query": "Документ"})).await;
    assert!(
        !bare_kind["result"]["candidates"]
            .as_array()
            .expect("candidates")
            .iter()
            .any(|c| c["category"] == "metadata_object" || c["display"] == "Заказ"),
        "bare kind name without dot must not match unrelated metadata objects: {bare_kind}"
    );

    for (query, expected_display, expected_graph_id) in [
        ("Роль.Кладовщик", "Кладовщик", None),
        ("HTTPСервис.Обмен", "Обмен", None),
        ("ОбщийМодуль.Цены", "Цены", Some("module/common/Цены")),
        ("РегламентноеЗадание.ОбменДанными", "ОбменДанными", Some("mdo/ScheduledJob/ОбменДанными")),
    ] {
        let resolved =
            call_tool(&client, "graph", json!({"action": "resolve", "query": query})).await;
        let cand = resolved["result"]["candidates"]
            .as_array()
            .and_then(|arr| arr.iter().find(|c| c["display"] == expected_display))
            .unwrap_or_else(|| {
                panic!("graph resolve({query}) must find {expected_display}: {resolved}")
            });
        if let Some(gid) = expected_graph_id {
            assert_eq!(
                cand["address"]["graph_id"],
                json!(gid),
                "graph resolve({query}) must merge graph_id={gid}: {cand}"
            );
        }
    }

    let _ = client.cancel().await;
}

/// Regressions for:
/// - extension modules/methods colliding with same-named base modules/methods in the call graph,
/// - deterministic platform string-call metadata references (`Тип`, `ОписаниеТипов`,
///   `ПредопределенноеЗначение`, `ОткрытьФорму`, `ПерейтиПоНавигационнойСсылке`) without
///   scanning arbitrary string literals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extension_graph_ids_and_platform_string_references() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };

    write(
        "bsl-analyzer.toml",
        "[source]\nroot = \"src/cf\"\nextensions = [{ name = \"Расш\", path = \"src/cfe/Расш\" }]\n",
    );
    write(
        "src/cf/Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="20000000-0000-0000-0000-000000000001">
    <Properties><Name>База</Name></Properties>
    <ChildObjects>
      <Catalog>Товары</Catalog>
      <CommonModule>РаботаСЦенами</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write(
        "src/cf/Catalogs/Товары.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Catalog uuid="20000000-0000-0000-0000-000000000010">
    <Properties><Name>Товары</Name></Properties>
  </Catalog>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/РаботаСЦенами.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="20000000-0000-0000-0000-000000000020">
    <Properties><Name>РаботаСЦенами</Name><Server>true</Server></Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/РаботаСЦенами/Ext/Module.bsl",
        "Функция ПрочитатьЦену(Товар) Экспорт\n\
         \tВозврат 0;\n\
         КонецФункции\n\n\
         Процедура СсылкиНаТовары()\n\
         \tТ1 = Тип(\"СправочникСсылка.Товары\");\n\
         \tТ2 = Новый ОписаниеТипов(\"СправочникСсылка.Товары\");\n\
         \tТ3 = ПредопределенноеЗначение(\"Справочник.Товары.ПустаяСсылка\");\n\
         \tОткрытьФорму(\"Справочник.Товары.Форма.ФормаВыбора\");\n\
         \tПерейтиПоНавигационнойСсылке(\"e1cib/list/Справочник.Товары\");\n\
         \tПроизвольная = \"Справочник.Товары\";\n\
         КонецПроцедуры\n",
    );

    write(
        "src/cfe/Расш/Configuration.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Configuration uuid="30000000-0000-0000-0000-000000000001">
    <Properties>
      <Name>Расш</Name>
      <ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>
    </Properties>
    <ChildObjects>
      <CommonModule>РаботаСЦенами</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write(
        "src/cfe/Расш/CommonModules/РаботаСЦенами.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="30000000-0000-0000-0000-000000000020">
    <Properties>
      <Name>РаботаСЦенами</Name>
      <ObjectBelonging>Adopted</ObjectBelonging>
      <ExtendedConfigurationObject>20000000-0000-0000-0000-000000000020</ExtendedConfigurationObject>
      <Server>true</Server>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cfe/Расш/CommonModules/РаботаСЦенами/Ext/Module.bsl",
        "&Вместо(\"ПрочитатьЦену\")\n\
         Функция ПрочитатьЦену(Товар) Экспорт\n\
         \tВозврат Расш_ЦенаТовара(Товар);\n\
         КонецФункции\n\n\
         Функция Расш_ЦенаТовара(Товар)\n\
         \tВозврат 42;\n\
         КонецФункции\n",
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    // 1. `graph resolve` returns both the base node and the extension-qualified node.
    let resolved = call_tool(
        &client,
        "graph",
        json!({"action": "resolve", "query": "РаботаСЦенами.ПрочитатьЦену"}),
    )
    .await;
    let ids: Vec<&str> = resolved["result"]["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .filter_map(|c| c["address"]["graph_id"].as_str())
        .collect();
    assert!(
        ids.contains(&"method/common/РаботаСЦенами/ПрочитатьЦену"),
        "base method node must keep unqualified ID: {resolved}"
    );
    assert!(
        ids.contains(&"method/ext/Расш/common/РаботаСЦенами/ПрочитатьЦену"),
        "extension method node must carry ext/<Ext>/ qualifier: {resolved}"
    );

    // 2. Base method has 0 callees; extension method has 1 callee with exact call_sites (no drift).
    let base_callees = call_tool(
        &client,
        "graph",
        json!({
            "action": "callees",
            "id": "method/common/РаботаСЦенами/ПрочитатьЦену",
            "call_sites": true
        }),
    )
    .await;
    assert_eq!(
        base_callees["result"]["edges"].as_array().expect("base edges").len(),
        0,
        "base ПрочитатьЦену must not inherit extension callees: {base_callees}"
    );

    let ext_callees = call_tool(
        &client,
        "graph",
        json!({
            "action": "callees",
            "id": "method/ext/Расш/common/РаботаСЦенами/ПрочитатьЦену",
            "call_sites": true
        }),
    )
    .await;
    let ext_edges = ext_callees["result"]["edges"].as_array().expect("ext edges");
    assert_eq!(ext_edges.len(), 1, "extension ПрочитатьЦену calls Расш_ЦенаТовара: {ext_callees}");
    assert_eq!(ext_edges[0]["to"], json!("method/ext/Расш/common/РаботаСЦенами/Расш_ЦенаТовара"));
    assert!(
        ext_edges[0]["call_sites"].as_array().is_some_and(|s| !s.is_empty()),
        "extension call site must verify against extension source without source_drifted: {ext_callees}"
    );
    assert!(
        ext_edges[0].get("call_sites_unavailable").is_none(),
        "must not report source_drifted: {ext_callees}"
    );

    // 3. Extension module node resolves and lists only extension methods.
    let ext_mod = call_tool(
        &client,
        "graph",
        json!({"action": "node", "id": "module/ext/Расш/common/РаботаСЦенами"}),
    )
    .await;
    let mod_methods: Vec<&str> = ext_mod["result"]["node"]["methods"]
        .as_array()
        .expect("module methods")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        mod_methods.contains(&"method/ext/Расш/common/РаботаСЦенами/Расш_ЦенаТовара"),
        "extension module node must list extension methods: {ext_mod}"
    );

    // 4. `references` finds all 5 deterministic platform string calls for `Справочник.Товары`
    //    and skips the arbitrary string literal.
    let refs = call_tool(
        &client,
        "references",
        json!({"symbol": "Справочник.Товары", "include_declaration": false}),
    )
    .await;
    let bsl_hits: Vec<&Value> = refs["references"]
        .as_array()
        .expect("references array")
        .iter()
        .filter(|h| h["location"]["path"].as_str().is_some_and(|p| p.ends_with("Ext/Module.bsl")))
        .collect();
    assert_eq!(
        bsl_hits.len(),
        5,
        "expected 5 deterministic platform string-call hits (excluding arbitrary string): {refs}"
    );

    let _ = client.cancel().await;
}
