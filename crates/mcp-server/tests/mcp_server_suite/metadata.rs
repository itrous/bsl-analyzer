//! End-to-end `metadata` over the real MCP transport, covering how a consumer tells
//! "not ready yet" from an answer.
//!
//! The distinction has to be readable from a field. A retry envelope a consumer fails to
//! recognize is handed to a model as prose: it spends a turn on "повторите запрос" or, worse,
//! reads it as the answer and concludes the object does not exist. So this suite classifies
//! responses exactly the way a client must — by `structuredContent.status` — and never by
//! matching the sentence, which can also occur inside a module body and reach a tool's output
//! as a genuine result.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use mcp_server::{serve_stream, McpProfile, McpServer, OnecConnection, SharedState};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Map, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

// Shared helpers for the gates in this binary; not every binary uses every one.
#[allow(dead_code)]
use super::common;
type Client = RunningService<RoleClient, ()>;

/// A minimal but valid configuration in a scratch dir, so the resident's on-disk caches never
/// land in the repo tree and every run starts cold.
fn stage_workspace() -> TempDir {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    std::fs::write(
        root.join("Configuration.xml"),
        "<Configuration><Name>ТестоваяКонфигурация</Name></Configuration>",
    )
    .expect("write Configuration.xml");
    let module = root.join("CommonModules").join("Сервер").join("Ext");
    std::fs::create_dir_all(&module).expect("mkdir module");
    std::fs::write(
        root.join("CommonModules").join("Сервер.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">\n\
         \t<CommonModule uuid=\"00000000-0000-0000-0000-000000000001\">\n\
         \t\t<Properties><Name>Сервер</Name><Server>true</Server></Properties>\n\
         \t</CommonModule>\n\
         </MetaDataObject>\n",
    )
    .expect("write module descriptor");
    std::fs::write(
        module.join("Module.bsl"),
        "&НаСервере\nФункция Считать() Экспорт Возврат 1; КонецФункции\n",
    )
    .expect("write module body");
    std::fs::create_dir_all(root.join("CommonForms").join("Настройки")).expect("mkdir common form");
    std::fs::write(
        root.join("CommonForms").join("Настройки.xml"),
        "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><CommonForm uuid='00000000-0000-0000-0000-000000000003'><Properties><Name>Настройки</Name><FormType>Managed</FormType></Properties></CommonForm></MetaDataObject>",
    )
    .expect("write common form descriptor");
    dir
}

fn stage_workspace_with_metadata_union() -> TempDir {
    let dir = stage_workspace();
    let catalogs = dir.path().join("Catalogs");
    std::fs::create_dir_all(&catalogs).expect("mkdir catalogs");
    let descriptor = |name: &str, uuid: &str, children: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.10">
  <Catalog uuid="{uuid}">
    <Properties><Name>{name}</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Общее представление</v8:content></v8:item></Synonym></Properties>
    <ChildObjects>{children}</ChildObjects>
  </Catalog>
</MetaDataObject>"#
        )
    };
    for (name, uuid) in [
        ("А", "00000000-0000-0000-0000-000000000011"),
        ("Б", "00000000-0000-0000-0000-000000000012"),
    ] {
        std::fs::write(catalogs.join(format!("{name}.xml")), descriptor(name, uuid, ""))
            .expect("write target catalog");
    }
    let attribute = r#"<Attribute uuid="00000000-0000-0000-0000-000000000014"><Properties><Name>СоставнойТип</Name><Synonym/><Type><v8:Type>cfg:CatalogRef.А</v8:Type><v8:Type>cfg:CatalogRef.Б</v8:Type></Type></Properties></Attribute>"#;
    std::fs::write(
        catalogs.join("Товары.xml"),
        descriptor("Товары", "00000000-0000-0000-0000-000000000013", attribute),
    )
    .expect("write sample catalog");
    dir
}

async fn workspace_client(root: &Path) -> Client {
    let state = SharedState::workspace(root.to_path_buf()).expect("valid workspace project");
    workspace_client_with_state(state).await
}

async fn workspace_client_with_state(state: SharedState) -> Client {
    let server = McpServer::new(McpProfile::Workspace, state);
    let (client_io, server_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    ().serve(client_io).await.expect("session initialized")
}

struct RejectingLiveService {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl RejectingLiveService {
    async fn start() -> Self {
        async fn reject(
            State(requests): State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> (StatusCode, &'static str) {
            requests.lock().expect("request log").push(body);
            (StatusCode::BAD_REQUEST, "unsupported metadata collection")
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let app =
            Router::new().route("/metadata-structure", post(reject)).with_state(requests.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind live fixture");
        let url = format!("http://{}", listener.local_addr().expect("fixture address"));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve live fixture");
        });
        Self { url, requests, task }
    }
}

impl Drop for RejectingLiveService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct RespondingLiveService {
    url: String,
    task: JoinHandle<()>,
}

impl RespondingLiveService {
    async fn start() -> Self {
        async fn structure(Json(_request): Json<Value>) -> Json<Value> {
            Json(json!({
                "name": "Товары",
                "full_name": "Справочник.Товары",
                "synonym": "Товары",
                "Реквизиты": [{
                    "name": "Составной",
                    "synonym": "Составной",
                    "type": "Объект, Объект",
                    "typeVariants": [
                        {"technicalName":"СправочникСсылка.А","presentation":"Объект"},
                        {"technicalName":"СправочникСсылка.Б","presentation":"Объект"}
                    ]
                }],
                "ТабличныеЧасти": [
                    {"name":"Строки","synonym":"Строки","attributes":[
                        {"name":"Ссылка","synonym":"Ссылка","type":"Объект, Объект","typeVariants":[
                            {"technicalName":"СправочникСсылка.А","presentation":"Объект"},
                            {"technicalName":null,"presentation":"НеизвестныйТип"}
                        ]}
                    ]},
                    {"name":"Пустая","synonym":"Пустая","attributes":[]}
                ]
            }))
        }

        async fn list(Json(_request): Json<Value>) -> Json<Value> {
            let items: Vec<Value> = (0..100)
                .map(|index| {
                    json!({
                        "name": format!("Имя{index}"),
                        "full_name": format!("Справочник.Имя{index}"),
                        "synonym": "Наименование".repeat(10),
                    })
                })
                .collect();
            Json(json!({"items": items, "returned": 100, "truncated": false}))
        }

        let app = Router::new()
            .route("/metadata-structure", post(structure))
            .route("/metadata-list", post(list));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind live fixture");
        let url = format!("http://{}", listener.local_addr().expect("fixture address"));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve live fixture");
        });
        Self { url, task }
    }
}

impl Drop for RespondingLiveService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn call(client: &Client, args: &[(&str, Value)]) -> CallToolResult {
    let args: Map<String, Value> =
        args.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect();
    client
        .call_tool(CallToolRequestParams::new("metadata").with_arguments(args))
        .await
        .expect("transport ok")
}

fn text_of(result: &CallToolResult) -> &str {
    result.content[0].as_text().expect("text content").text.as_str()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_list_publishes_the_mode_dependent_object_type_contract() {
    let ws = stage_workspace();
    let client = workspace_client(ws.path()).await;
    let tools = client.list_tools(Default::default()).await.expect("tools/list");
    let metadata = tools.tools.iter().find(|tool| tool.name == "metadata").expect("metadata tool");

    let description = metadata
        .description
        .as_deref()
        .expect("metadata description")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(description.contains("source mode or auto without `connection`"), "{description}");
    assert!(description.contains("infobase mode or auto with `connection`"), "{description}");
    assert!(description.contains("source-only form layout"), "{description}");

    let properties = metadata.input_schema["properties"].as_object().expect("input properties");
    let object_type = properties["object_type"]["description"]
        .as_str()
        .expect("object_type doc")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(object_type.contains("`mode=source`"), "{object_type}");
    assert!(object_type.contains("`mode=infobase`"), "{object_type}");
    assert!(object_type.contains("without singular/plural conversion"), "{object_type}");

    let mut fields: Vec<&str> = properties.keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "action",
            "connection",
            "filter",
            "form_name",
            "max_items",
            "max_output_tokens",
            "meta_type",
            "mode",
            "name_mask",
            "object_name",
            "object_type",
            "predefined_code",
            "root_id",
            "template_name",
        ],
        "the schema publishes all source inspection selectors",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_and_auto_without_connection_keep_form_on_the_source_path() {
    let ws = stage_workspace();
    let live = RejectingLiveService::start().await;
    let mut state = SharedState::workspace(ws.path().to_path_buf()).expect("valid workspace");
    state.add_onec_connection(
        "live".into(),
        OnecConnection::new(onec_client::Client::new(&live.url, "", ""), false),
    );
    let client = workspace_client_with_state(state).await;

    let mut patience = common::Patience::new(
        test_utils::wait::hang_guard(Duration::from_secs(60)),
        Duration::from_millis(100),
    );
    let source = loop {
        let result = call(
            &client,
            &[
                ("action", json!("form")),
                ("mode", json!("source")),
                ("connection", json!("live")),
                ("object_type", json!("CommonForm")),
            ],
        )
        .await;
        if result.structured_content.as_ref().and_then(|body| body["status"].as_str())
            != Some("loading")
        {
            break result;
        }
        assert!(patience.allows(), "the workspace resident never became ready: {result:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        text_of(&source).contains("Настройки"),
        "explicit source mode must read XML: {source:?}"
    );

    let auto = call(
        &client,
        &[("action", json!("form")), ("mode", json!("auto")), ("object_type", json!("CommonForm"))],
    )
    .await;
    assert!(
        text_of(&auto).contains("Настройки"),
        "auto without connection must read XML: {auto:?}"
    );
    assert!(live.requests.lock().expect("request log").is_empty(), "source paths touched live 1C");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documented_source_object_example_returns_the_parsed_union_over_mcp() {
    let ws = stage_workspace_with_metadata_union();
    let client = workspace_client(ws.path()).await;
    let mut deadline =
        common::Patience::new(common::STATE_CEILING, std::time::Duration::from_millis(100));

    loop {
        let result = call(
            &client,
            &[
                ("action", json!("object")),
                ("mode", json!("source")),
                ("object_type", json!("Справочник")),
                ("object_name", json!("Товары")),
            ],
        )
        .await;
        let text = text_of(&result);
        if text.starts_with("Метаданные загружаются") {
            assert!(deadline.allows(), "the workspace resident never became ready");
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        assert!(text.contains("| СоставнойТип | Справочник.А; Справочник.Б |"), "{text}");
        assert!(text.contains("Полнота типов: complete"), "{text}");
        break;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infobase_and_auto_with_connection_pass_object_type_through_once() {
    let ws = stage_workspace();
    let live = RejectingLiveService::start().await;
    let mut state = SharedState::workspace(ws.path().to_path_buf()).expect("valid workspace");
    state.add_onec_connection(
        "live".into(),
        OnecConnection::new(onec_client::Client::new(&live.url, "", ""), false),
    );
    let client = workspace_client_with_state(state).await;

    for (mode, object_type) in [("infobase", "Справочники"), ("auto", "Справочник")]
    {
        let arguments = Map::from_iter([
            ("action".into(), json!("object")),
            ("mode".into(), json!(mode)),
            ("connection".into(), json!("live")),
            ("object_type".into(), json!(object_type)),
            ("object_name".into(), json!("Партнеры")),
        ]);
        let error = client
            .call_tool(CallToolRequestParams::new("metadata").with_arguments(arguments))
            .await
            .expect_err("the fixture rejects the live request");
        assert!(error.to_string().contains("unsupported metadata collection"), "{error}");
    }

    assert_eq!(
        *live.requests.lock().expect("request log"),
        [
            json!({"meta_type": "Справочники", "name": "Партнеры"}),
            json!({"meta_type": "Справочник", "name": "Партнеры"}),
        ],
        "plural and invalid singular forms must each reach the live service unchanged, once",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_metadata_object_and_tree_obey_the_combined_output_budget() {
    let ws = stage_workspace();
    let live = RespondingLiveService::start().await;
    let mut state = SharedState::workspace(ws.path().to_path_buf()).expect("valid workspace");
    state.add_onec_connection(
        "live".into(),
        OnecConnection::new(onec_client::Client::new(&live.url, "", ""), false),
    );
    let client = workspace_client_with_state(state).await;

    let object = call(
        &client,
        &[
            ("action", json!("object")),
            ("mode", json!("infobase")),
            ("connection", json!("live")),
            ("object_type", json!("Справочники")),
            ("object_name", json!("Товары")),
            ("max_output_tokens", json!(700)),
        ],
    )
    .await;
    let body = object.structured_content.as_ref().expect("live object structuredContent");
    assert_eq!(body["schema_version"], "2");
    assert_eq!(body["completeness"]["status"], "partial");
    assert_eq!(body["truncated"], true);
    assert!(body["completeness"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason["code"] == "output_budget"));
    let result_bytes = serde_json::to_vec(&object.content).unwrap().len()
        + serde_json::to_vec(body).unwrap().len();
    assert!(result_bytes <= 700 * 4, "{result_bytes} bytes");

    let full = call(
        &client,
        &[
            ("action", json!("object")),
            ("mode", json!("infobase")),
            ("connection", json!("live")),
            ("object_type", json!("Справочники")),
            ("object_name", json!("Товары")),
            ("max_output_tokens", json!(2000)),
        ],
    )
    .await;
    let full = full.structured_content.as_ref().expect("full live object");
    assert_eq!(full["truncated"], false);
    assert_eq!(full["object"]["ТабличныеЧасти"][1]["attributes"], json!([]));

    let tiny_arguments: Map<String, Value> = [
        ("action", json!("object")),
        ("mode", json!("infobase")),
        ("connection", json!("live")),
        ("object_type", json!("Справочники")),
        ("object_name", json!("Товары")),
        ("max_output_tokens", json!(1)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    let tiny = client
        .call_tool(CallToolRequestParams::new("metadata").with_arguments(tiny_arguments))
        .await;
    assert!(tiny.is_err(), "a minimum envelope too large for the budget must be rejected");

    let tree = call(
        &client,
        &[
            ("action", json!("tree")),
            ("mode", json!("infobase")),
            ("connection", json!("live")),
            ("meta_type", json!("Справочники")),
            ("max_items", json!(100)),
            ("max_output_tokens", json!(700)),
        ],
    )
    .await;
    let body = tree.structured_content.as_ref().expect("live tree structuredContent");
    assert!(!tree.is_error.unwrap_or(false));
    assert!(body["items"].as_array().unwrap().len() < 100);
    assert_eq!(body["returned"], body["items"].as_array().unwrap().len());
    assert_eq!(body["truncated"], true);
    let result_bytes =
        serde_json::to_vec(&tree.content).unwrap().len() + serde_json::to_vec(body).unwrap().len();
    assert!(result_bytes <= 700 * 4, "{result_bytes} bytes");
}

/// A call issued while the resident builds answers with the retry envelope, and one issued
/// after it is ready answers with the configuration summary — both distinguishable by
/// `structuredContent.status` alone. The small fixture may finish loading before the first
/// response; the loading envelope itself is also covered by the metadata unit test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cold_info_call_is_classifiable_by_status_alone() {
    let ws = stage_workspace();
    let client = workspace_client(ws.path()).await;

    let mut deadline =
        common::Patience::new(common::STATE_CEILING, std::time::Duration::from_millis(100));
    loop {
        let result = call(&client, &[("action", json!("info"))]).await;
        let loading =
            result.structured_content.as_ref().is_some_and(|body| body["status"] == "loading");
        if !loading {
            let text = text_of(&result);
            assert!(
                text.starts_with("# Конфигурация:") && text.contains("Общие модули: 1"),
                "a ready `info` answers with the configuration summary: {text}",
            );
            break;
        }

        let body = result.structured_content.as_ref().expect("the envelope is structured");
        assert!(
            body["detail"].as_str().is_some_and(|detail| !detail.is_empty()),
            "the retry envelope says why it is not ready: {body}",
        );
        assert!(
            text_of(&result).starts_with("Метаданные загружаются"),
            "the human sentence stays alongside the envelope: {}",
            text_of(&result),
        );
        assert!(deadline.allows(), "the resident never became ready: {body}",);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `status` answers off the lifecycle, not off a built resident, so it must report a state
/// immediately — that is what makes polling it cheaper than firing `info` and reading the
/// envelope. Its shape is the resident's, shared with `diagnostics status`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_reports_the_resident_lifecycle_right_away() {
    let ws = stage_workspace();
    let client = workspace_client(ws.path()).await;

    let result = call(&client, &[("action", json!("status"))]).await;
    let body = result.structured_content.as_ref().expect("status is structured");

    let state = body["state"].as_str().expect("status reports a state");
    assert!(
        matches!(state, "idle" | "loading" | "ready"),
        "an unexpected lifecycle state for a live workspace: {body}",
    );
    assert!(body["generation"].is_number(), "status carries the resident generation: {body}");
    assert!(body["reload"].is_string(), "status carries the reload state: {body}");
}

/// Readiness is a property of this server, not of the requested mode. A client with named 1C
/// connections passes `connection` on every metadata call; if `status` were routed behind the
/// infobase branch it would answer "action unavailable in infobase mode" for that client only,
/// which reads as "this build has no status action" rather than "wrong mode".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_answers_even_when_a_connection_is_passed() {
    let ws = stage_workspace();
    let client = workspace_client(ws.path()).await;

    let result =
        call(&client, &[("action", json!("status")), ("connection", json!("производственная"))])
            .await;
    let body = result.structured_content.as_ref().expect("status is structured");

    assert!(body["state"].is_string(), "status still reports the resident lifecycle: {body}");
}

/// Regression gate covering #1218 (tree counts, constant type in metadata & symbol_info,
/// extension `root_id` compatibility, tree substring filter + structuredContent, plural hint,
/// configuration info metadata) and #1178 (progressive budget trimming for object & form cards).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_tree_info_constant_root_id_and_budget_trimming_contract() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let ns = r#"xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.17""#;
    let write_file = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let mdo_xml = |kind: &str, name: &str, props: &str, inner: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject {ns}>
  <{kind} uuid="00000000-0000-0000-0000-000000000001">
    <Properties><Name>{name}</Name>{props}</Properties>
    {inner}
  </{kind}>
</MetaDataObject>"#
        )
    };

    write_file(
        "bsl-analyzer.toml",
        "[source]\nroot = \"src/cf\"\nextensions = [\"src/cfe/Доработки\"]\n",
    );
    write_file(
        "src/cf/Configuration.xml",
        &mdo_xml(
            "Configuration",
            "Демо",
            "<ScriptVariant>Russian</ScriptVariant><Vendor>Фирма</Vendor><Version>1.2.3</Version>",
            "<ChildObjects><Catalog>Товары</Catalog><Constant>ОсновнойСклад</Constant><CommonForm>Вопрос</CommonForm><DocumentJournal>Продажи</DocumentJournal><SessionParameter>Пользователь</SessionParameter></ChildObjects>",
        ),
    );
    let mut big_attrs = String::new();
    for i in 0..50 {
        big_attrs.push_str(&format!(
            r#"<Attribute uuid="00000000-0000-0000-0000-000000001{:03}"><Properties><Name>Реквизит{i:03}</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Реквизит {i:03}</v8:content></v8:item></Synonym><Type><v8:Type>xs:boolean</v8:Type></Type></Properties></Attribute>"#,
            i
        ));
    }
    write_file(
        "src/cf/Catalogs/Товары.xml",
        &mdo_xml("Catalog", "Товары", "", &format!("<ChildObjects>{big_attrs}</ChildObjects>")),
    );
    write_file(
        "src/cf/Constants/ОсновнойСклад.xml",
        &mdo_xml(
            "Constant",
            "ОсновнойСклад",
            "<Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type>",
            "",
        ),
    );
    write_file(
        "src/cf/CommonForms/Вопрос.xml",
        &mdo_xml("CommonForm", "Вопрос", "<FormType>Managed</FormType>", ""),
    );
    let mut form_items = String::new();
    for i in 0..45 {
        form_items.push_str(&format!(
            r#"<InputField name="Поле{i:03}" id="{id}"><DataPath>Поле{i:03}</DataPath></InputField>"#,
            id = i + 10
        ));
    }
    write_file(
        "src/cf/CommonForms/Вопрос/Ext/Form.xml",
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.17">
  <ChildItems>{form_items}</ChildItems>
</Form>"#
        ),
    );
    write_file(
        "src/cf/DocumentJournals/Продажи.xml",
        &mdo_xml("DocumentJournal", "Продажи", "", ""),
    );
    write_file(
        "src/cf/SessionParameters/Пользователь.xml",
        &mdo_xml(
            "SessionParameter",
            "Пользователь",
            "<Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type>",
            "",
        ),
    );

    // Extension
    write_file(
        "src/cfe/Доработки/Configuration.xml",
        &mdo_xml(
            "Configuration",
            "Доработки",
            "<ObjectBelonging>Adopted</ObjectBelonging><Version>0.9.1</Version>",
            "<ChildObjects><CommonForm>др_Форма</CommonForm><CommonModule>др_Цены</CommonModule></ChildObjects>",
        ),
    );
    write_file(
        "src/cfe/Доработки/CommonForms/др_Форма.xml",
        &mdo_xml("CommonForm", "др_Форма", "<FormType>Managed</FormType>", ""),
    );
    write_file(
        "src/cfe/Доработки/CommonForms/др_Форма/Ext/Form.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?><Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.17"/>"#,
    );
    write_file(
        "src/cfe/Доработки/CommonModules/др_Цены.xml",
        &mdo_xml("CommonModule", "др_Цены", "<Server>true</Server>", ""),
    );
    write_file(
        "src/cfe/Доработки/CommonModules/др_Цены/Ext/Module.bsl",
        "Функция др_Скидка() Экспорт\n\tВозврат 1;\nКонецФункции\n",
    );

    let client = workspace_client(root).await;

    // Wait for resident ready via `metadata info`.
    let mut deadline =
        common::Patience::new(common::STATE_CEILING, std::time::Duration::from_millis(100));
    let info_result = loop {
        let res = call(&client, &[("action", json!("info"))]).await;
        if res.structured_content.as_ref().is_none_or(|b| b["status"] != "loading") {
            break res;
        }
        assert!(deadline.allows(), "resident did not become ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    // #1218.7 + #1218.1: info carries version/vendor/script_variant and true total object count.
    let info_body = info_result.structured_content.as_ref().expect("info structuredContent");
    assert_eq!(info_body["configuration"]["version"], "1.2.3");
    assert_eq!(info_body["configuration"]["vendor"], "Фирма");
    assert_eq!(info_body["configuration"]["script_variant"], "Russian");
    assert_eq!(info_body["configuration"]["total_objects"], 5);
    assert_eq!(info_body["configuration"]["extensions"][0]["version"], "0.9.1");
    assert_eq!(info_body["configuration"]["extensions"][0]["total_objects"], 2);

    // #1218.1 + #1218.5: tree returns structuredContent and counts all declared categories.
    let tree = call(&client, &[("action", json!("tree"))]).await;
    let tree_body = tree.structured_content.as_ref().expect("tree structuredContent");
    assert_eq!(tree_body["total"], 5);
    assert_eq!(tree_body["categories"]["ОбщаяФорма"], 1);
    assert_eq!(tree_body["categories"]["ЖурналДокументов"], 1);
    assert_eq!(tree_body["categories"]["ПараметрСеанса"], 1);
    assert_eq!(tree_body["extensions"][0]["total"], 2);
    assert_eq!(tree_body["extensions"][0]["categories"]["ОбщаяФорма"], 1);

    // #1218.1: tree filter by extra category ("ОбщаяФорма") finds base and extension forms.
    let tree_forms =
        call(&client, &[("action", json!("tree")), ("filter", json!("ОбщаяФорма"))]).await;
    let forms_text = text_of(&tree_forms);
    assert!(forms_text.contains("Вопрос") && forms_text.contains("др_Форма"), "{forms_text}");

    // #1218.4: tree filter substring fallback finds `Товары` by `"Товар"`.
    let tree_sub = call(&client, &[("action", json!("tree")), ("filter", json!("Товар"))]).await;
    assert!(text_of(&tree_sub).contains("Товары"), "{}", text_of(&tree_sub));
    assert_eq!(tree_sub.structured_content.as_ref().unwrap()["matched_by"], "substring");

    // #1218.2: Constant card shows `constant_type` in metadata object AND symbol_info.
    let constant = call(
        &client,
        &[
            ("action", json!("object")),
            ("object_type", json!("Константа")),
            ("object_name", json!("ОсновнойСклад")),
        ],
    )
    .await;
    assert!(text_of(&constant).contains("Справочник.Товары"), "{}", text_of(&constant));
    let constant_body = constant.structured_content.as_ref().unwrap();
    assert!(!constant_body["object"]["constant_type"].is_null());

    let sym = client
        .call_tool(CallToolRequestParams::new("symbol_info").with_arguments(Map::from_iter([(
            "symbol".to_owned(),
            json!("Константа.ОсновнойСклад"),
        )])))
        .await
        .expect("symbol_info call");
    let sym_body = sym.structured_content.expect("symbol_info structuredContent");
    assert!(
        sym_body["signature"].as_str().is_some_and(|sig| sig.contains("Справочник.Товары")),
        "symbol_info constant signature must carry constant type: {sym_body}"
    );

    // #1218.3: metadata form accepts BOTH `"Доработки"` and `"src/cfe/Доработки"`, and lists
    // available roots on unknown `root_id`.
    for root_spelling in ["Доработки", "src/cfe/Доработки"] {
        let form = call(
            &client,
            &[
                ("action", json!("form")),
                ("object_type", json!("ОбщаяФорма")),
                ("form_name", json!("др_Форма")),
                ("root_id", json!(root_spelling)),
            ],
        )
        .await;
        assert_eq!(
            form.structured_content.as_ref().unwrap()["object"]["name"],
            "др_Форма",
            "root_id={root_spelling}"
        );
    }
    let bad_root = client
        .call_tool(CallToolRequestParams::new("metadata").with_arguments(Map::from_iter([
            ("action".to_owned(), json!("form")),
            ("object_type".to_owned(), json!("ОбщаяФорма")),
            ("form_name".to_owned(), json!("др_Форма")),
            ("root_id".to_owned(), json!("НеизвестныйКорень")),
        ])))
        .await
        .expect_err("unknown root_id must fail");
    assert!(
        bad_root.to_string().contains("Доработки"),
        "error must list available roots: {bad_root}"
    );

    // #1218.6: plural `Справочники` hints singular `Справочник`.
    let plural_err = client
        .call_tool(CallToolRequestParams::new("metadata").with_arguments(Map::from_iter([
            ("action".to_owned(), json!("object")),
            ("object_type".to_owned(), json!("Справочники")),
            ("object_name".to_owned(), json!("Товары")),
        ])))
        .await
        .expect_err("plural MdoType must be refused with hint");
    assert!(plural_err.to_string().contains("Справочник"), "{plural_err}");

    // #1178: 50-attribute catalog at default and tight (900-token) budgets, plus 45-element
    // form at 900 tokens, return partial cards (NOT `object: null`) with `required_output_tokens`
    // and without stale per-member completeness reasons.
    for budget in [None, Some(900)] {
        let mut args = vec![
            ("action", json!("object")),
            ("object_type", json!("Справочник")),
            ("object_name", json!("Товары")),
        ];
        if let Some(tokens) = budget {
            args.push(("max_output_tokens", json!(tokens)));
        }
        let big_catalog = call(&client, &args).await;
        let cat_body = big_catalog.structured_content.as_ref().unwrap();
        assert!(
            cat_body["object"].is_object(),
            "50-attr catalog (budget={budget:?}) must not degrade to null: {cat_body}"
        );
        assert!(!cat_body["object"]["attributes"].as_array().unwrap().is_empty());
        if budget.is_some() {
            let reasons = cat_body["completeness"]["reasons"].as_array().unwrap();
            assert!(
                !reasons.iter().any(|r| r["path"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("/object/read_properties/members/"))),
                "stale per-member reasons must be pruned: {reasons:?}"
            );
        }
    }

    // Unfiltered `tree` on a small budget must truncate gracefully instead of returning budget_too_small.
    let tight_tree =
        call(&client, &[("action", json!("tree")), ("max_output_tokens", json!(100))]).await;
    assert!(!text_of(&tight_tree).is_empty());

    let big_form = call(
        &client,
        &[
            ("action", json!("form")),
            ("object_type", json!("ОбщаяФорма")),
            ("form_name", json!("Вопрос")),
            ("max_output_tokens", json!(900)),
        ],
    )
    .await;
    let form_body = big_form.structured_content.as_ref().unwrap();
    assert!(
        form_body["object"].is_object(),
        "45-element form must trim progressively: {form_body}"
    );
    assert!(!form_body["object"]["form"]["elements"].as_array().unwrap().is_empty());
    assert!(form_body["required_output_tokens"].as_u64().is_some());

    client.cancel().await.ok();
}

/// Two legacy extensions with the same leaf name (`a/Ext` and `b/Ext`) must stay distinguishable
/// when addressed by their workspace `root_id` (`"b/Ext"`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_role_preserves_identity_across_same_leaf_name_extensions() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let write_file = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write_file(
        "bsl-analyzer.toml",
        "[source]\nroot = \"cf\"\nextensions = [\"a/Ext\", \"pkg/a/Ext\", { name = \"pkg/a/Ext\", path = \"other\" }]\nexternals = [{ name = \"E\", path = \"epf\" }]\n",
    );
    write_file(
        "cf/Configuration.xml",
        "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration><Properties><Name>Base</Name></Properties></Configuration></MetaDataObject>",
    );
    write_file(
        "epf/R.xml",
        "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><ExternalReport uuid='3696c164-ad14-4a0d-b659-10e3bf6d6ad2'><Properties><Name>R</Name></Properties></ExternalReport></MetaDataObject>",
    );
    std::fs::create_dir_all(root.join("epf/R/Forms")).unwrap();
    for (prefix, uuid) in [
        ("a/Ext", "00000000-0000-0000-0000-000000000001"),
        ("pkg/a/Ext", "00000000-0000-0000-0000-000000000002"),
        ("other", "00000000-0000-0000-0000-000000000003"),
    ] {
        write_file(
            &format!("{prefix}/Configuration.xml"),
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration><Properties><Name>Ext</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties></Configuration></MetaDataObject>",
        );
        write_file(
            &format!("{prefix}/Roles/Reader.xml"),
            &format!(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Role uuid='{uuid}'><Properties><Name>Reader</Name></Properties></Role></MetaDataObject>"
            ),
        );
        write_file(
            &format!("{prefix}/CommonForms/Dialog.xml"),
            &format!(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><CommonForm uuid='{uuid}'><Properties><Name>Dialog</Name><FormType>Managed</FormType></Properties></CommonForm></MetaDataObject>"
            ),
        );
        write_file(
            &format!("{prefix}/CommonForms/Dialog/Ext/Form.xml"),
            "<?xml version='1.0' encoding='UTF-8'?><Form xmlns='http://v8.1c.ru/8.3/xcf/logform' version='2.17'/>",
        );
    }

    let client = workspace_client(root).await;
    let mut deadline =
        common::Patience::new(common::STATE_CEILING, std::time::Duration::from_millis(100));
    loop {
        let res = call(&client, &[("action", json!("info"))]).await;
        if res.structured_content.as_ref().is_none_or(|b| b["status"] != "loading") {
            break;
        }
        assert!(deadline.allows(), "resident did not become ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let role_b = call(
        &client,
        &[
            ("action", json!("object")),
            ("object_type", json!("Role")),
            ("object_name", json!("Reader")),
            ("root_id", json!("pkg/a/Ext")),
        ],
    )
    .await;
    assert_eq!(
        role_b.structured_content.as_ref().unwrap()["object"]["identity"]["uuid"],
        "00000000-0000-0000-0000-000000000002"
    );

    // Listing forms under an external report whose closure includes both duplicate-leaf
    // extensions must emit distinct, round-trippable `root_id` values (`a/Ext`, `pkg/a/Ext`).
    let ext_form_list = call(
        &client,
        &[("action", json!("form")), ("object_type", json!("CommonForm")), ("root_id", json!("E"))],
    )
    .await;
    let ext_roots: Vec<String> = ext_form_list.structured_content.as_ref().unwrap()["object"]
        ["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["root_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ext_roots, vec!["a/Ext".to_owned(), "pkg/a/Ext".to_owned(), "other".to_owned()]);
    for (emitted_id, expected_uuid) in [
        (&ext_roots[1], "00000000-0000-0000-0000-000000000002"),
        (&ext_roots[2], "00000000-0000-0000-0000-000000000003"),
    ] {
        let form_roundtrip = call(
            &client,
            &[
                ("action", json!("form")),
                ("object_type", json!("CommonForm")),
                ("form_name", json!("Dialog")),
                ("root_id", json!(emitted_id)),
            ],
        )
        .await;
        assert_eq!(
            form_roundtrip.structured_content.as_ref().unwrap()["object"]["identity"]["uuid"],
            expected_uuid
        );
    }

    // `tree` with filter emits unique, round-trippable `root_id`s (`a/Ext`, `pkg/a/Ext`, `other`).
    let role_tree = call(&client, &[("action", json!("tree")), ("filter", json!("Role"))]).await;
    let scopes: Vec<&str> = role_tree.structured_content.as_ref().unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["scope"].as_str().unwrap())
        .collect();
    assert_eq!(scopes, vec!["a/Ext", "pkg/a/Ext", "other"]);

    client.cancel().await.ok();
}

/// An unambiguous explicit extension label (`Sales` at `ext/Sales`) must take precedence over
/// a different extension whose workspace path happens to equal `"Sales"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_explicit_extension_label_beats_colliding_workspace_path() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let write_file = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write_file(
        "bsl-analyzer.toml",
        "[source]\nroot = \"cf\"\nextensions = [{ name = \"Sales\", path = \"ext/Sales\" }, { name = \"Archive\", path = \"Sales\" }]\n",
    );
    write_file(
        "cf/Configuration.xml",
        "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration><Properties><Name>Base</Name></Properties></Configuration></MetaDataObject>",
    );
    for (prefix, name, uuid) in [
        ("ext/Sales", "Sales", "00000000-0000-0000-0000-000000000001"),
        ("Sales", "Archive", "00000000-0000-0000-0000-000000000002"),
    ] {
        write_file(
            &format!("{prefix}/Configuration.xml"),
            &format!(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Configuration><Properties><Name>{name}</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties></Configuration></MetaDataObject>"
            ),
        );
        write_file(
            &format!("{prefix}/Roles/Reader.xml"),
            &format!(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Role uuid='{uuid}'><Properties><Name>Reader</Name></Properties></Role></MetaDataObject>"
            ),
        );
    }

    let client = workspace_client(root).await;
    let mut deadline =
        common::Patience::new(common::STATE_CEILING, std::time::Duration::from_millis(100));
    loop {
        let res = call(&client, &[("action", json!("info"))]).await;
        if res.structured_content.as_ref().is_none_or(|b| b["status"] != "loading") {
            break;
        }
        assert!(deadline.allows(), "resident did not become ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let role = call(
        &client,
        &[
            ("action", json!("object")),
            ("object_type", json!("Role")),
            ("object_name", json!("Reader")),
            ("root_id", json!("Sales")),
        ],
    )
    .await;
    assert_eq!(
        role.structured_content.as_ref().unwrap()["object"]["identity"]["uuid"],
        "00000000-0000-0000-0000-000000000001"
    );

    client.cancel().await.ok();
}
