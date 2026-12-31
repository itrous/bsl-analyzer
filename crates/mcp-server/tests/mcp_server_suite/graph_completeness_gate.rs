//! Contract gate for graph resolution and completeness honesty.
//!
//! Every dynamic or statically-unresolvable construct in BSL/SDBL must either
//! produce the expected static edge or mark `freshness.completeness` as `partial`
//! with a non-empty machine-readable reason code — never an empty/missing edge
//! paired with `completeness.status == "complete"`.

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

fn edge_endpoints(body: &Value) -> Vec<String> {
    body["result"]["edges"]
        .as_array()
        .unwrap_or_else(|| panic!("expected result.edges array in {body}"))
        .iter()
        .filter_map(|e| e["to"].as_str().or_else(|| e["from"].as_str()).map(str::to_owned))
        .collect()
}

fn reason_codes(body: &Value) -> Vec<&str> {
    body["freshness"]["completeness"]["reasons"]
        .as_array()
        .expect("completeness.reasons")
        .iter()
        .filter_map(|r| r["code"].as_str())
        .collect()
}

fn assert_resolved_or_honestly_partial(
    label: &str,
    body: &Value,
    expected_endpoint: &str,
    expected_reason: &str,
) {
    let endpoints = edge_endpoints(body);
    if endpoints.iter().any(|ep| ep == expected_endpoint) {
        return;
    }
    let status = body["freshness"]["completeness"]["status"].as_str().unwrap_or_default();
    let codes = reason_codes(body);
    assert_eq!(
        status, "partial",
        "{label}: missing expected edge '{expected_endpoint}' MUST NOT report completeness=complete: {body}"
    );
    assert!(
        codes.contains(&expected_reason),
        "{label}: expected reason '{expected_reason}', got {codes:?} in {body}"
    );
    assert_eq!(
        body["result"]["incomplete"],
        json!(true),
        "{label}: result.incomplete must mirror partial completeness"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graph_completeness_gate_never_returns_empty_complete_on_dynamic_constructs() {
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
      <Catalog>Товары</Catalog>
      <Catalog>Goods</Catalog>
      <InformationRegister>Цены</InformationRegister>
      <InformationRegister>Пометки</InformationRegister>
      <DataProcessor>Обмен</DataProcessor>
      <CommonModule>ОбщегоНазначения</CommonModule>
      <CommonModule>ЦеныМодуль</CommonModule>
      <CommonModule>Запуск</CommonModule>
      <CommonModule>Запросы</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    for (rel, kind, name, uuid) in [
        ("src/cf/Catalogs/Товары.xml", "Catalog", "Товары", "10000000-0000-0000-0000-000000000002"),
        ("src/cf/Catalogs/Goods.xml", "Catalog", "Goods", "10000000-0000-0000-0000-000000000003"),
        (
            "src/cf/InformationRegisters/Пометки.xml",
            "InformationRegister",
            "Пометки",
            "10000000-0000-0000-0000-000000000005",
        ),
        (
            "src/cf/DataProcessors/Обмен.xml",
            "DataProcessor",
            "Обмен",
            "10000000-0000-0000-0000-000000000006",
        ),
    ] {
        write(
            rel,
            &format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <{kind} uuid="{uuid}"><Properties><Name>{name}</Name></Properties></{kind}>
</MetaDataObject>"#
            ),
        );
    }
    write(
        "src/cf/InformationRegisters/Цены.xml",
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <InformationRegister uuid="10000000-0000-0000-0000-000000000004">
    <Properties><Name>Цены</Name></Properties>
    <ChildObjects>
      <Dimension uuid="10000000-0000-0000-0000-000000000040"><Properties><Name>Товар</Name></Properties></Dimension>
    </ChildObjects>
  </InformationRegister>
</MetaDataObject>"#,
    );
    for (name, uuid) in [
        ("ОбщегоНазначения", "10000000-0000-0000-0000-000000000010"),
        ("ЦеныМодуль", "10000000-0000-0000-0000-000000000011"),
        ("Запуск", "10000000-0000-0000-0000-000000000012"),
        ("Запросы", "10000000-0000-0000-0000-000000000013"),
    ] {
        write(
            &format!("src/cf/CommonModules/{name}.xml"),
            &format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="{uuid}"><Properties><Name>{name}</Name><Server>true</Server></Properties></CommonModule>
</MetaDataObject>"#
            ),
        );
    }

    write(
        "src/cf/CommonModules/ОбщегоНазначения/Ext/Module.bsl",
        "Функция ОбщийМодуль(Имя) Экспорт\n\tВозврат Вычислить(Имя);\nКонецФункции\n",
    );
    write(
        "src/cf/CommonModules/ЦеныМодуль/Ext/Module.bsl",
        "Процедура Пересчитать() Экспорт\nКонецПроцедуры\n\nПроцедура Обновить() Экспорт\nКонецПроцедуры\n\nПроцедура Подключиться()\nКонецПроцедуры\n\nПроцедура КоллизияВТомЖеМодуле(ЦеныМодуль) Экспорт\n\tЦеныМодуль.Подключиться();\nКонецПроцедуры\n",
    );
    write(
        "src/cf/DataProcessors/Обмен/Ext/ObjectModule.bsl",
        "Процедура Подключиться() Экспорт\nКонецПроцедуры\n",
    );
    write(
        "src/cf/CommonModules/Запуск/Ext/Module.bsl",
        r#"Процедура Цепочкой() Экспорт
	ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль").Пересчитать();
КонецПроцедуры

Процедура ПослеНеопределено(Включено) Экспорт
	Модуль = Неопределено;
	Если Включено Тогда
		Модуль = ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль");
	КонецЕсли;
	Если Модуль <> Неопределено Тогда
		Модуль.Пересчитать();
	КонецЕсли;
КонецПроцедуры

Процедура ПослеДругогоЗначения(Включено, Запасной) Экспорт
	Модуль = Запасной;
	Если Включено Тогда
		Модуль = ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль");
	КонецЕсли;
	Модуль.Обновить();
КонецПроцедуры

Процедура ЗатененныйВладелец() Экспорт
	ОбщегоНазначения = Неопределено;
	ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль").Подключиться();
КонецПроцедуры

Процедура ЧерезПеременную() Экспорт
	Обработка = Обработки.Обмен.Создать();
	Обработка.Подключиться();
КонецПроцедуры

Функция ПолучитьОбъект()
	Возврат Обработки.Обмен.Создать();
КонецФункции

Процедура ЦепочкаДинамика() Экспорт
	ПолучитьОбъект().Подключиться();
КонецПроцедуры

Процедура ЧерезПеременнуюСИменемМодуля() Экспорт
	ЦеныМодуль = Обработки.Обмен.Создать();
	ЦеныМодуль.Подключиться();
КонецПроцедуры

Процедура МертваяВетка(ЦеныМодуль) Экспорт
	#Если Сервер И Не Сервер Тогда
		ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль").Пересчитать();
		ЦеныМодуль.Подключиться();
	#КонецЕсли
КонецПроцедуры

Процедура А() Экспорт
КонецПроцедуры

Процедура Б() Экспорт
	А();
КонецПроцедуры

Процедура В(Х)
	Х.А();
	Х.Б();
КонецПроцедуры

Процедура ПлатформенныйМетод() Экспорт
	Массив = Новый Массив;
	Массив.Добавить(1);
КонецПроцедуры
"#,
    );
    write(
        "src/cf/CommonModules/Запросы/Ext/Module.bsl",
        r##"Функция ЧерезСсылка() Экспорт
	Возврат "ВЫБРАТЬ
	|	П.Предмет КАК Предмет
	|ИЗ
	|	РегистрСведений.Пометки КАК П
	|ГДЕ
	|	П.Предмет ССЫЛКА Справочник.Товары";
КонецФункции

Функция ViaRefs() Экспорт
	Возврат "SELECT
	|	M.Предмет AS Item
	|FROM
	|	InformationRegister.Пометки AS M
	|WHERE
	|	M.Предмет REFS Catalog.Goods";
КонецФункции

Функция КусокВСкобках() Экспорт
	Текст = "ВЫБРАТЬ
	|	Т.Ссылка КАК Ссылка
	|ИЗ
	|	Справочник.Товары КАК Т
	|	#Соединения";
	Соединение = "{ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Цены КАК Ц
	|	ПО Ц.Товар = Т.Ссылка}";
	Возврат СтрЗаменить(Текст, "#Соединения", Соединение);
КонецФункции

Функция ДописанныйЗапрос() Экспорт
	Текст = "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ";
	Текст = Текст + "ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Цены КАК Ц ПО Ц.Товар = Т.Ссылка";
	Возврат Новый Запрос(Текст);
КонецФункции

Функция Прямой() Экспорт
	Возврат "ВЫБРАТЬ * ИЗ РегистрСведений.Цены";
КонецФункции

Функция ЗаменаВКонструкторе() Экспорт
	Текст = "ВЫБРАТЬ * ИЗ Справочник.Товары";
	Возврат Новый Запрос(СтрЗаменить(Текст, "Товары", "Goods"));
КонецФункции

Функция ПерезаписьВладельцаЗапроса() Экспорт
	З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары");
	З = Новый Запрос(СтрЗаменить(З.Текст, "Товары", "Goods"));
	Возврат З;
КонецФункции

Функция ЗаменаПоРезультатуЗапроса() Экспорт
	З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары");
	Возврат СтрЗаменить(З.Выполнить().Выгрузить()[0].Имя, "а", "б");
КонецФункции

Процедура ПодсказкаИТекстовыйДокумент(Имя) Экспорт
	Сообщить("Выбрать файл... " + Имя);
	ТекстовыйДокумент = Новый ТекстовыйДокумент;
	ТекстовыйДокумент.Текст = "Выбрать " + Имя;
КонецПроцедуры

Функция ЧастиЗапроса() Экспорт
	Источник = "ИЗ Справочник.Товары";
	Возврат Новый Запрос("ВЫБРАТЬ * " + Источник);
КонецФункции

Функция ЗапросТекстДинамика(Поля, Флаг, ГотовыйЗапрос) Экспорт
	Запрос = Новый Запрос;
	Если Флаг Тогда
		Запрос = ГотовыйЗапрос;
	Иначе
		Запрос.Текст = "ВЫБРАТЬ " + Поля;
	КонецЕсли;
	Возврат Запрос;
КонецФункции

Функция КвалифицированнаяЗвездочка() Экспорт
	Источник = "ИЗ Справочник.Товары КАК Т";
	З = Новый Запрос;
	З.Текст = "ВЫБРАТЬ Т.* " + Источник;
	Возврат З.Выполнить();
КонецФункции

Функция ВыборВТернарнике(Флаг, ЗапаснойТекст) Экспорт
	Текст = "ВЫБРАТЬ * ИЗ Справочник.Товары";
	Текст = СтрЗаменить(?(Флаг, Текст, ЗапаснойТекст), "Товары", "Goods");
	Возврат Новый Запрос(Текст);
КонецФункции

Функция ОстатокПоМодулю() Экспорт
	Возврат "ВЫБРАТЬ 5%2 КАК Остаток";
КонецФункции
"##,
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    // 1. One-liner `ОбщегоНазначения.ОбщийМодуль("ЦеныМодуль").Пересчитать()` resolves in both graph and references.
    let callers_recalc = call_tool(
        &client,
        "graph",
        json!({"action": "callers", "id": "method/common/ЦеныМодуль/Пересчитать"}),
    )
    .await;
    assert!(
        edge_endpoints(&callers_recalc).contains(&"method/common/Запуск/Цепочкой".to_string()),
        "inline CommonModule(\"ЦеныМодуль\").Пересчитать() must appear in callers: {callers_recalc}"
    );
    assert_eq!(callers_recalc["freshness"]["completeness"]["status"], "complete");

    let callees_chain = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/Цепочкой"}),
    )
    .await;
    assert!(
        edge_endpoints(&callees_chain)
            .contains(&"method/common/ЦеныМодуль/Пересчитать".to_string()),
        "inline CommonModule(\"ЦеныМодуль\").Пересчитать() must appear in callees: {callees_chain}"
    );

    // `Неопределено` on the other path neither hides the edge nor leaves the call counted as
    // dynamic; any other value there still does.
    assert!(
        edge_endpoints(&callers_recalc)
            .contains(&"method/common/Запуск/ПослеНеопределено".to_string()),
        "a module variable first set to Неопределено must appear in callers: {callers_recalc}"
    );
    let callees_undefined = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ПослеНеопределено"}),
    )
    .await;
    assert!(
        edge_endpoints(&callees_undefined)
            .contains(&"method/common/ЦеныМодуль/Пересчитать".to_string()),
        "a module variable first set to Неопределено must appear in callees: {callees_undefined}"
    );
    assert_eq!(
        callees_undefined["freshness"]["completeness"]["status"], "complete",
        "the resolved call must not stay counted as dynamic: {callees_undefined}"
    );
    let callees_other_value = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ПослеДругогоЗначения"}),
    )
    .await;
    assert!(
        !edge_endpoints(&callees_other_value)
            .contains(&"method/common/ЦеныМодуль/Обновить".to_string()),
        "an unknown value on the other path must not resolve to ЦеныМодуль.Обновить: {callees_other_value}"
    );
    assert!(
        reason_codes(&callees_other_value).contains(&"unresolved_dynamic_calls"),
        "an unknown value on the other path keeps the call dynamic: {callees_other_value}"
    );

    let refs_recalc =
        call_tool(&client, "references", json!({"symbol": "ЦеныМодуль.Пересчитать"})).await;
    let launch_ref_lines: Vec<u64> = refs_recalc["references"]
        .as_array()
        .expect("references array")
        .iter()
        .filter(|r| r["location"]["path"].as_str().is_some_and(|p| p.contains("Запуск")))
        .filter_map(|r| r["location"]["range"]["start_line"].as_u64())
        .collect();
    assert!(
        launch_ref_lines.contains(&1),
        "references must find inline CommonModule(\"ЦеныМодуль\").Пересчитать() on line 1: {refs_recalc}"
    );

    // 2. SDBL `ССЫЛКА` and `REFS` yield `query_ref` edges and stay `complete`.
    let refs_ru = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/common/Запросы/ЧерезСсылка",
            "dir": "out",
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    assert!(
        edge_endpoints(&refs_ru).contains(&"mdo/Catalog/Товары".to_string()),
        "ССЫЛКА must yield query_ref edge: {refs_ru}"
    );
    assert_eq!(refs_ru["freshness"]["completeness"]["status"], "complete");

    let refs_en = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/common/Запросы/ViaRefs",
            "dir": "out",
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    assert!(
        edge_endpoints(&refs_en).contains(&"mdo/Catalog/Goods".to_string()),
        "REFS must yield query_ref edge: {refs_en}"
    );
    assert_eq!(refs_en["freshness"]["completeness"]["status"], "complete");

    // 3. Gate table: variable-receiver calls, chained dynamic calls, shadowed inline CM,
    //    and dynamically assembled queries must NEVER return missing edge + `complete`.
    let callers_connect = call_tool(
        &client,
        "graph",
        json!({"action": "callers", "id": "method/object/DataProcessor/Обмен/Подключиться"}),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "variable-receiver callers",
        &callers_connect,
        "method/common/Запуск/ЧерезПеременную",
        "unresolved_dynamic_calls",
    );

    let callees_var = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ЧерезПеременную"}),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "variable-receiver callees",
        &callees_var,
        "method/object/DataProcessor/Обмен/Подключиться",
        "unresolved_dynamic_calls",
    );

    let callees_dyn_chain = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ЦепочкаДинамика"}),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "chained dynamic call callees",
        &callees_dyn_chain,
        "method/object/DataProcessor/Обмен/Подключиться",
        "unresolved_dynamic_calls",
    );

    let callees_shadowed = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ЗатененныйВладелец"}),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "shadowed inline CommonModule callees",
        &callees_shadowed,
        "method/object/DataProcessor/Обмен/Подключиться",
        "unresolved_dynamic_calls",
    );

    // Variable whose name collides with a common module (including inside that same module
    // when only a private method exists) must be flagged.
    for method in [
        "method/common/Запуск/ЧерезПеременнуюСИменемМодуля",
        "method/common/ЦеныМодуль/КоллизияВТомЖеМодуле",
    ] {
        let callees_var_cm_name = call_tool(
            &client,
            "graph",
            json!({"action": "callees", "id": method, "edge_kinds": ["call"]}),
        )
        .await;
        assert_resolved_or_honestly_partial(
            "variable named after common module callees",
            &callees_var_cm_name,
            "method/object/DataProcessor/Обмен/Подключиться",
            "unresolved_dynamic_calls",
        );
    }

    // Dead `#Если` branch with inline CommonModule call must not emit dynamic calls.
    let callees_dead = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/МертваяВетка"}),
    )
    .await;
    assert_eq!(callees_dead["freshness"]["completeness"]["status"], "complete");

    // Multi-method depth=2 callers must not attribute the combined count to only the first method.
    let callers_depth2 = call_tool(
        &client,
        "graph",
        json!({"action": "callers", "id": "method/common/Запуск/А", "depth": 2, "edge_kinds": ["call"]}),
    )
    .await;
    assert_eq!(callers_depth2["freshness"]["completeness"]["status"], "partial");
    let detail_depth2 = callers_depth2["freshness"]["completeness"]["reasons"][0]["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(
        detail_depth2.contains("2 traversed methods") && !detail_depth2.contains("'А'"),
        "multi-method incoming dynamic call detail must not blame a single method: {callers_depth2}"
    );

    // Provenance filters that can return call edges (`unresolved`, `visibility_blocked`)
    // must keep `unresolved_dynamic_calls` active.
    for prov in ["unresolved", "visibility_blocked"] {
        let callers_prov = call_tool(
            &client,
            "graph",
            json!({
                "action": "callers",
                "id": "method/common/Запуск/А",
                "edge_kinds": ["call"],
                "provenance": [prov],
            }),
        )
        .await;
        assert_resolved_or_honestly_partial(
            "callers with call provenance filter",
            &callers_prov,
            "method/common/Запуск/В",
            "unresolved_dynamic_calls",
        );
    }

    // Unrelated edge_kinds filter must not be polluted by dynamic calls.
    let var_query_only = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/common/Запуск/ЧерезПеременную",
            "dir": "out",
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    assert_eq!(var_query_only["freshness"]["completeness"]["status"], "complete");

    // Platform method on a local variable whose name matches no exported user method stays complete.
    let platform_only = call_tool(
        &client,
        "graph",
        json!({"action": "callees", "id": "method/common/Запуск/ПлатформенныйМетод"}),
    )
    .await;
    assert_eq!(platform_only["freshness"]["completeness"]["status"], "complete");

    // Dynamic query text (`#Соединения` + `СтрЗаменить`, separate-statement append,
    // constructor-wrapped StrReplace, and dynamic `"ВЫБРАТЬ * " + Источник`).
    for (label, method, expected_target) in [
        (
            "placeholder + StrReplace query",
            "method/common/Запросы/КусокВСкобках",
            "mdo/InformationRegister/Цены",
        ),
        (
            "appended query text",
            "method/common/Запросы/ДописанныйЗапрос",
            "mdo/InformationRegister/Цены",
        ),
        (
            "constructor StrReplace query",
            "method/common/Запросы/ЗаменаВКонструкторе",
            "mdo/Catalog/Goods",
        ),
        (
            "reassigned query owner StrReplace",
            "method/common/Запросы/ПерезаписьВладельцаЗапроса",
            "mdo/Catalog/Goods",
        ),
        ("dynamic concat stub query", "method/common/Запросы/ЧастиЗапроса", "mdo/Catalog/Товары"),
        (
            "Query.Text dynamic concat",
            "method/common/Запросы/ЗапросТекстДинамика",
            "mdo/Catalog/Товары",
        ),
        (
            "qualified star dynamic concat",
            "method/common/Запросы/КвалифицированнаяЗвездочка",
            "mdo/Catalog/Товары",
        ),
        ("ternary StrReplace query", "method/common/Запросы/ВыборВТернарнике", "mdo/Catalog/Goods"),
    ] {
        let out_q = call_tool(
            &client,
            "graph",
            json!({
                "action": "neighbors",
                "id": method,
                "dir": "out",
                "edge_kinds": ["query_ref"],
            }),
        )
        .await;
        assert_resolved_or_honestly_partial(label, &out_q, expected_target, "dynamic_query_text");
    }

    // Valid SDBL modulo operator `5%2`, StrReplace on query execution result, and UI/text
    // concatenations starting with "Выбрать" must stay static (`complete`).
    for method in [
        "method/common/Запросы/ОстатокПоМодулю",
        "method/common/Запросы/ЗаменаПоРезультатуЗапроса",
        "method/common/Запросы/ПодсказкаИТекстовыйДокумент",
    ] {
        let static_q = call_tool(
            &client,
            "graph",
            json!({
                "action": "neighbors",
                "id": method,
                "dir": "out",
            }),
        )
        .await;
        assert_eq!(
            static_q["freshness"]["completeness"]["status"], "complete",
            "{method} must stay complete: {static_q}"
        );
    }

    // Provenance filter that excludes `inferred` must not be polluted by `dynamic_query_text`.
    let prov_filtered_q = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/common/Запросы/ДописанныйЗапрос",
            "dir": "out",
            "edge_kinds": ["query_ref"],
            "provenance": ["string_resolved"],
        }),
    )
    .await;
    assert_eq!(prov_filtered_q["freshness"]["completeness"]["status"], "complete");

    // Depth-2 traversal reaching an MDO node on hop 2 must flag incoming dynamic queries.
    let depth2_q = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/common/Запросы/Прямой",
            "dir": "both",
            "depth": 2,
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "depth-2 query_ref traversal through register",
        &depth2_q,
        "method/common/Запросы/ДописанныйЗапрос",
        "dynamic_query_text",
    );

    let in_reg_q = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "mdo/InformationRegister/Цены",
            "dir": "in",
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    assert_resolved_or_honestly_partial(
        "incoming query_ref to register with dynamic queries in workspace",
        &in_reg_q,
        "method/common/Запросы/КусокВСкобках",
        "dynamic_query_text",
    );

    client.cancel().await.ok();
}

/// A dynamically assembled query text may read anything a static query can, so the incoming
/// side of an attribute, of a tabular section and of its column all have to say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graph_completeness_gate_incoming_reads_of_every_query_target_admit_dynamic_queries() {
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
      <Catalog>Товары</Catalog>
      <CommonModule>Запросы</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write(
        "src/cf/Catalogs/Товары.xml",
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Catalog uuid="10000000-0000-0000-0000-000000000002">
    <Properties><Name>Товары</Name></Properties>
    <ChildObjects>
      <Attribute uuid="10000000-0000-0000-0000-000000000020"><Properties><Name>Артикул</Name><Type><v8:Type xmlns:v8="http://v8.1c.ru/8.1/data/core">xs:string</v8:Type></Type></Properties></Attribute>
      <TabularSection uuid="10000000-0000-0000-0000-000000000021">
        <Properties><Name>Цены</Name></Properties>
        <ChildObjects>
          <Attribute uuid="10000000-0000-0000-0000-000000000022"><Properties><Name>Приоритет</Name><Type><v8:Type xmlns:v8="http://v8.1c.ru/8.1/data/core">xs:string</v8:Type></Type></Properties></Attribute>
        </ChildObjects>
      </TabularSection>
    </ChildObjects>
  </Catalog>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/Запросы.xml",
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="10000000-0000-0000-0000-000000000010"><Properties><Name>Запросы</Name><Server>true</Server></Properties></CommonModule>
</MetaDataObject>"#,
    );
    write(
        "src/cf/CommonModules/Запросы/Ext/Module.bsl",
        r#"Функция Реквизит() Экспорт
	Возврат "ВЫБРАТЬ Т.Артикул ИЗ Справочник.Товары КАК Т";
КонецФункции

Функция Колонка() Экспорт
	Возврат "ВЫБРАТЬ Ц.Приоритет ИЗ Справочник.Товары.Цены КАК Ц";
КонецФункции

Функция Собранный(Источник) Экспорт
	Возврат Новый Запрос("ВЫБРАТЬ * ИЗ " + Источник);
КонецФункции
"#,
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    for (id, reader) in [
        ("attribute/Catalog/Товары/Артикул", Some("method/common/Запросы/Реквизит")),
        ("tabular_section/Catalog/Товары/Цены", None),
        ("ts_attr/Catalog/Товары/Цены/Приоритет", Some("method/common/Запросы/Колонка")),
    ] {
        let incoming = |edge_kind: &'static str| {
            call_tool(
                &client,
                "graph",
                json!({"action": "neighbors", "id": id, "dir": "in", "edge_kinds": [edge_kind]}),
            )
        };
        let reads = incoming("query_ref").await;
        assert_eq!(edge_endpoints(&reads), Vec::from_iter(reader), "{id}: {reads}");
        assert_eq!(reads["freshness"]["completeness"]["status"], "partial", "{id}: {reads}");
        assert_eq!(reason_codes(&reads), ["dynamic_query_text"], "{id}: {reads}");

        let owner = incoming("contains").await;
        assert_eq!(owner["freshness"]["completeness"]["status"], "complete", "{id}: {owner}");
    }

    client.cancel().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graph_completeness_gate_external_without_config_registers_query_ref() {
    let dir = stdx::test_temp::tempdir().expect("scratch workspace");
    let root = dir.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };

    write(
        "bsl-analyzer.toml",
        "[source]\nextensions = []\nexternals = [{ name = \"ПланПолива\", path = \"src/epf/ПланПолива\" }]\n",
    );
    write(
        "src/epf/ПланПолива/ПланПолива.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <ExternalDataProcessor uuid="5009b97a-0753-5101-85ef-af473b6c18c1">
    <Properties><Name>ПланПолива</Name></Properties>
  </ExternalDataProcessor>
</MetaDataObject>"#,
    );
    write(
        "src/epf/ПланПолива/ПланПолива/Ext/ObjectModule.bsl",
        r#"Функция ВсеРегистры() Экспорт
	Возврат Новый Запрос("ВЫБРАТЬ
	|	З.Грядка КАК Грядка
	|ИЗ
	|	РегистрСведений.ЗамерыВлажности.СрезПоследних КАК З
	|		ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрНакопления.РасходВоды.Остатки КАК Р
	|		ПО З.Грядка = Р.Грядка
	|		ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрБухгалтерии.УчетПолива КАК Б
	|		ПО З.Грядка = Б.Грядка
	|		ВНУТРЕННЕЕ СОЕДИНЕНИЕ РегистрРасчета.НачисленияСадовникам КАК Н
	|		ПО З.Грядка = Н.Грядка
	|		ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Грядки КАК Г
	|		ПО З.Грядка = Г.Ссылка
	|ГДЕ
	|	З.Грядка ССЫЛКА Справочник.Категории");
КонецФункции
"#,
    );

    let client = workspace_client(root).await;
    wait_ready(&client).await;

    let res = call_tool(
        &client,
        "graph",
        json!({
            "action": "neighbors",
            "id": "method/file/src/epf/ПланПолива/ПланПолива/Ext/ObjectModule.bsl::ВсеРегистры",
            "dir": "out",
            "edge_kinds": ["query_ref"],
        }),
    )
    .await;
    let endpoints = edge_endpoints(&res);
    for expected in [
        "mdo/InformationRegister/ЗамерыВлажности",
        "mdo/AccumulationRegister/РасходВоды",
        "mdo/AccountingRegister/УчетПолива",
        "mdo/CalculationRegister/НачисленияСадовникам",
        "mdo/Catalog/Грядки",
        "mdo/Catalog/Категории",
    ] {
        assert!(
            endpoints.iter().any(|e| e == expected),
            "external without base config must emit query_ref to {expected}: {res}"
        );
    }

    client.cancel().await.ok();
}
