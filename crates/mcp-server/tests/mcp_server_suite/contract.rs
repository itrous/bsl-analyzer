//! The contract declaration over a real MCP session: a consumer must be able to discover
//! and read it with the standard `resources/list` + `resources/read` calls, without
//! knowing anything build-specific beforehand.

use mcp_server::{contract, serve_stream, McpProfile, McpServer, SharedState, ToolGate};
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, ResourceContents};
use rmcp::{ServiceError, ServiceExt};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

/// The reference profile needs no workspace build, and the resource is profile-independent.
fn reference_server() -> McpServer {
    McpServer::new(
        McpProfile::Reference,
        SharedState::reference(None, bsl_platform::ProcessPlatform::instance()),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
async fn contract_is_discoverable_and_readable_over_a_session() {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(reference_server(), server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let info = client.peer_info().expect("server info after initialize");
    assert!(info.capabilities.resources.is_some(), "resources capability not advertised");
    // A consumer reads `serverInfo` to learn which analyzer build it is talking to, so it
    // must name the analyzer rather than the transport library underneath it. The field is
    // optional on a negotiated peer because discovery responses need not carry it; an
    // absent identity is as much a contract break here as a wrong one.
    let server_info = info.server_info.as_ref().expect("server identity after initialize");
    assert_eq!(server_info.name, "bsl-analyzer");

    let listed = client.list_resources(None).await.expect("resources/list");
    assert!(
        listed.resources.iter().any(|r| r.uri == contract::CONTRACT_URI),
        "contract resource is not listed: {listed:?}"
    );

    let read = client
        .read_resource(ReadResourceRequestParams::new(contract::CONTRACT_URI))
        .await
        .expect("resources/read");
    let [ResourceContents::TextResourceContents { text, .. }] = &read.contents[..] else {
        panic!("expected one text content, got {:?}", read.contents);
    };
    let doc: serde_json::Value = serde_json::from_str(text).expect("contract is valid JSON");

    assert_eq!(doc["contract_version"], contract::CONTRACT_VERSION);
    assert_eq!(doc["build_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        doc["transports"]["workspace"]["broker-required"],
        serde_json::json!({
            "backend_pid_required": true,
            "backend_pid_source": "supervisor launching bsl-analyzer-app directly",
            "auto_launch": false,
            "stdio_fallback": false,
            "peer_identity": "supervised-pid+platform-trust",
            "platforms": mcp_server::broker::SUPERVISED_PID_PLATFORMS
        })
    );

    // Both profiles are declared regardless of which one is serving: a consumer choosing a
    // profile must be able to see what it would get before starting that server.
    let workspace = &doc["mcp"]["profiles"]["workspace"]["tools"];
    let names: Vec<&str> =
        workspace.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"diagnostics"), "{names:?}");

    let diagnostics =
        workspace.as_array().unwrap().iter().find(|t| t["name"] == "diagnostics").unwrap();
    let actions: Vec<&str> = diagnostics["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["catalog", "schema", "status", "file", "snippet", "workspace"]);

    let file_action =
        diagnostics["actions"].as_array().unwrap().iter().find(|a| a["name"] == "file").unwrap();
    assert_eq!(file_action["required"], serde_json::json!(["path"]));

    let tools = client.list_tools(Default::default()).await.expect("tools/list");
    let syntax_help =
        tools.tools.iter().find(|tool| tool.name == "syntax_help").expect("syntax_help is listed");
    assert!(
        syntax_help.output_schema.as_ref().is_some_and(|schema| {
            serde_json::to_string(schema.as_ref())
                .is_ok_and(|schema| schema.contains("schema_version"))
        }),
        "syntax_help publishes a versioned outputSchema"
    );
    let result = client
        .call_tool(
            CallToolRequestParams::new("syntax_help")
                .with_arguments(Map::from_iter([("name".to_owned(), json!("Массив"))])),
        )
        .await
        .expect("syntax_help call");
    let body = result.structured_content.expect("syntax_help structuredContent");
    assert_eq!(body["schema_version"], "3");
    assert_eq!(body["kind"], "type");
    assert_eq!(body["name"], "Массив");
    assert!(
        result.content.first().and_then(|content| content.as_text()).is_some(),
        "legacy text content remains available"
    );

    client.cancel().await.expect("session closed");
}

/// Nothing else is served under the contract scheme; a typo must fail loudly rather than
/// return some other resource.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_resource_uri_is_rejected() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(serve_stream(reference_server(), server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let err = client
        .read_resource(ReadResourceRequestParams::new("bsl-analyzer://nope"))
        .await
        .expect_err("unknown resource must be an error");
    assert!(err.to_string().contains("nope"), "{err}");

    client.cancel().await.expect("session closed");
}

/// A parameter the declaration says an action needs, with the other declared parameters
/// present so the probe fails on this one alone.
struct Probe {
    tool: String,
    action: String,
    omitted: String,
    arguments: Map<String, Value>,
}

fn dummy_for(ty: &str) -> Value {
    match ty {
        "integer" | "number" => json!(1),
        "boolean" => json!(true),
        "object" => json!({}),
        ty if ty.starts_with("array<") => json!(["x"]),
        _ => json!("x"),
    }
}

/// `require()` runs before the readiness gate for most tools, so a missing parameter comes
/// back as a parameter error even against an empty workspace. Graph resolves its
/// arguments inside the gate instead, where an unbuilt project answers "still loading"
/// before it ever looks at them — probing them would assert on the gate, not the contract.
fn resolves_arguments_behind_the_readiness_gate(tool: &str) -> bool {
    tool == "graph"
}

fn probes(profile: &Value) -> Vec<Probe> {
    let mut probes = Vec::new();
    for tool in profile["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let types: std::collections::HashMap<&str, &str> = tool["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["name"].as_str().unwrap(), p["type"].as_str().unwrap()))
            .collect();
        for action in tool["actions"].as_array().unwrap() {
            let action_name = action["name"].as_str().unwrap();
            if resolves_arguments_behind_the_readiness_gate(name) {
                continue;
            }
            let required: Vec<&str> = action["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap())
                .collect();
            for omitted in &required {
                let mut arguments = Map::new();
                arguments.insert("action".into(), json!(action_name));
                for other in required.iter().filter(|r| *r != omitted) {
                    arguments.insert((*other).into(), dummy_for(types[*other]));
                }
                // Schema-level required parameters must be present or the call fails on
                // deserialization instead of reaching the action's own check.
                for param in tool["params"].as_array().unwrap() {
                    let param_name = param["name"].as_str().unwrap();
                    if param["required"] == json!(true)
                        && param_name != "action"
                        && param_name != *omitted
                    {
                        arguments.insert(param_name.into(), dummy_for(types[param_name]));
                    }
                }
                probes.push(Probe {
                    tool: name.to_string(),
                    action: action_name.to_string(),
                    omitted: (*omitted).to_string(),
                    arguments,
                });
            }
        }
    }
    probes
}

/// The declaration's required-parameter lists are hand-written, and the unknown-action
/// messages are generated from the same tables — so a table that drifted from the dispatch
/// code would drift consistently and every string comparison would still pass. This asks
/// the running server instead: omit a parameter the contract calls required, and the tool
/// must reject the call for exactly that parameter.
async fn assert_required_params_are_enforced(server: McpServer, profile_key: &str) {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let doc = contract::document();
    let probes = probes(&doc["mcp"]["profiles"][profile_key]);
    assert!(!probes.is_empty(), "no required parameters declared for profile {profile_key}");

    for probe in probes {
        let call = client.call_tool(
            CallToolRequestParams::new(probe.tool.clone()).with_arguments(probe.arguments.clone()),
        );
        // A rejection reaches the caller in one of two shapes. Our own guards raise a
        // JSON-RPC error; a parameter that serde rejects before the tool body runs comes
        // back as a result flagged `isError`, carrying the same reason as text. Accepting
        // only the first shape would make this gate pass vacuously on every tool whose
        // required parameter is enforced by deserialization rather than by a hand-written
        // check.
        let rejection = match call.await {
            Err(err) => err.to_string(),
            Ok(result) => {
                assert_eq!(
                    result.is_error,
                    Some(true),
                    "{}/{} accepted a call without the required '{}': {:?}",
                    probe.tool,
                    probe.action,
                    probe.omitted,
                    probe.arguments
                );
                result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .map(|text| text.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        let explicit = format!("'{}' is required", probe.omitted);
        let serde = format!("missing field `{}`", probe.omitted);
        assert!(
            rejection.contains(&explicit) || rejection.contains(&serde),
            "{}/{} rejected a call missing '{}' for another reason: {rejection}",
            probe.tool,
            probe.action,
            probe.omitted
        );
    }

    client.cancel().await.expect("session closed");
}

/// The full call the declaration says is complete: the action plus every parameter it
/// declares required.
fn complete_calls(profile: &Value) -> Vec<Probe> {
    let mut calls = Vec::new();
    for tool in profile["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let types: std::collections::HashMap<&str, &str> = tool["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["name"].as_str().unwrap(), p["type"].as_str().unwrap()))
            .collect();
        for action in tool["actions"].as_array().unwrap() {
            let action_name = action["name"].as_str().unwrap();
            if resolves_arguments_behind_the_readiness_gate(name)
                || reaches_out_of_process(name, action_name)
            {
                continue;
            }
            let mut arguments = Map::new();
            arguments.insert("action".into(), json!(action_name));
            for required in action["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                arguments.insert(required.into(), dummy_for(types[required]));
            }
            for param in tool["params"].as_array().unwrap() {
                let param_name = param["name"].as_str().unwrap();
                if param["required"] == json!(true) && param_name != "action" {
                    arguments.insert(param_name.into(), dummy_for(types[param_name]));
                }
            }
            calls.push(Probe {
                tool: name.to_string(),
                action: action_name.to_string(),
                omitted: String::new(),
                arguments,
            });
        }
    }
    calls
}

/// `debug attach` opens a TCP connection to the address it is handed, so a probe with a
/// placeholder host would leave the process. Nothing else here talks to the outside world:
/// the other actions stop at "no 1C connection configured" or at an empty workspace.
fn reaches_out_of_process(tool: &str, action: &str) -> bool {
    tool == "debug" && action == "attach"
}

/// The mirror of [`assert_required_params_are_enforced`]: that one catches a requirement
/// the declaration invented, this one catches a requirement it forgot. Hand the tool
/// everything the contract says an action needs, and no answer may still be "'x' is
/// required" — that would be a `require()` in the dispatch code with no counterpart in the
/// declaration, which is how a consumer ends up with a call the contract promised.
async fn assert_no_undeclared_requirements(server: McpServer, profile_key: &str) {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let doc = contract::document();
    let calls = complete_calls(&doc["mcp"]["profiles"][profile_key]);
    assert!(!calls.is_empty(), "no actions probed for profile {profile_key}");

    for call in calls {
        let answer = client
            .call_tool(
                CallToolRequestParams::new(call.tool.clone())
                    .with_arguments(call.arguments.clone()),
            )
            .await;
        if let Err(err) = answer {
            let err = err.to_string();
            assert!(
                !err.contains("is required"),
                "{}/{} needs a parameter the contract does not declare: {err}",
                call.tool,
                call.action
            );
        }
    }

    client.cancel().await.expect("session closed");
}

fn workspace_server(root: &TempDir) -> McpServer {
    McpServer::new(
        McpProfile::Workspace,
        SharedState::workspace(
            root.path().to_path_buf(),
            bsl_platform::ProcessPlatform::instance(),
        )
        .expect("valid workspace project"),
    )
}

async fn budgeted_platform_list(server: McpServer) -> (Value, String) {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    let client = ().serve(client_io).await.expect("session initialized");
    let result = client
        .call_tool(CallToolRequestParams::new("search").with_arguments(Map::from_iter([
            ("action".to_owned(), json!("list_platform")),
            ("max_output_tokens".to_owned(), json!(1_000)),
        ])))
        .await
        .expect("list_platform call");
    let body = result.structured_content.expect("list_platform structuredContent");
    let text = result.content[0].as_text().expect("list_platform text mirror").text.clone();
    client.cancel().await.expect("session closed");
    (body, text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
async fn shared_platform_listing_is_identical_in_workspace_and_reference_profiles() {
    let ws = stdx::test_temp::tempdir().unwrap();
    let workspace = budgeted_platform_list(workspace_server(&ws)).await;
    let reference = budgeted_platform_list(reference_server()).await;

    assert_eq!(workspace, reference);
    assert_eq!(workspace.0["action"], "list_platform");
    assert_eq!(workspace.0["schema_version"], "1");
    assert_eq!(workspace.0["budget_exhausted"], true);
    assert!(workspace.0["shown"].as_u64().unwrap() < workspace.0["total"].as_u64().unwrap());
}

/// A server on the state that has neither a workspace nor a reference worker. The catalog calls
/// read neither, and nothing is left running once the session closes.
fn catalog_server(profile: McpProfile) -> McpServer {
    McpServer::new(profile, SharedState::shared(bsl_platform::ProcessPlatform::instance()))
}

/// Same as `contract_is_discoverable_and_readable_over_a_session` in what it asks of
/// `syntax_help`, which asks the help corpus; the built-in catalog holds the type `Массив` too.
/// The card is opened by name and then by the `reference_id` the listing gives for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syntax_help_answers_by_name_and_by_reference_id_over_a_session_on_the_built_in_catalog() {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(catalog_server(McpProfile::Reference), server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let tools = client.list_tools(Default::default()).await.expect("tools/list");
    let syntax_help =
        tools.tools.iter().find(|tool| tool.name == "syntax_help").expect("syntax_help is listed");
    assert!(
        syntax_help.output_schema.as_ref().is_some_and(|schema| {
            serde_json::to_string(schema.as_ref())
                .is_ok_and(|schema| schema.contains("schema_version"))
        }),
        "syntax_help publishes a versioned outputSchema"
    );

    let by_name = client
        .call_tool(
            CallToolRequestParams::new("syntax_help")
                .with_arguments(Map::from_iter([("name".to_owned(), json!("Массив"))])),
        )
        .await
        .expect("syntax_help call by name");
    let body = by_name.structured_content.expect("syntax_help structuredContent");
    assert_eq!(body["schema_version"], "3");
    assert_eq!(body["kind"], "type");
    assert_eq!(body["name"], "Массив");
    assert!(
        by_name.content.first().and_then(|content| content.as_text()).is_some(),
        "legacy text content remains available"
    );

    let listing = client
        .call_tool(CallToolRequestParams::new("search").with_arguments(Map::from_iter([
            ("action".to_owned(), json!("list_platform")),
            ("kind".to_owned(), json!("type")),
            ("name".to_owned(), json!("массив")),
            ("max_output_tokens".to_owned(), json!(50_000)),
        ])))
        .await
        .expect("list_platform call");
    let items =
        listing.structured_content.expect("list_platform structuredContent")["items"].clone();
    let reference_id = items
        .as_array()
        .expect("the listing carries items")
        .iter()
        .find(|item| item["name"] == "Массив")
        .expect("the type Массив is listed")["reference_id"]
        .as_str()
        .expect("an item carries its reference_id")
        .to_owned();

    let by_id = client
        .call_tool(
            CallToolRequestParams::new("syntax_help")
                .with_arguments(Map::from_iter([("reference_id".to_owned(), json!(reference_id))])),
        )
        .await
        .expect("syntax_help call by reference_id");
    let body = by_id.structured_content.expect("syntax_help structuredContent");
    assert_eq!(body["schema_version"], "3");
    assert_eq!(body["kind"], "type");
    assert_eq!(body["name"], "Массив");

    client.cancel().await.expect("session closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syntax_help_refuses_mixed_missing_and_closed_branch_arguments_with_invalid_params() {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(catalog_server(McpProfile::Reference), server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    for (label, arguments) in [
        ("mixed selectors", json!({"name": "Массив", "reference_id": "type::x~digest"})),
        ("no selector", json!({})),
        ("type_name without name", json!({"type_name": "Массив"})),
        (
            "unknown key in reference branch",
            json!({"reference_id": "type::x~digest", "future": true}),
        ),
        ("unknown key in name branch", json!({"name": "Массив", "type": "Массив"})),
    ] {
        let result = client
            .call_tool(
                CallToolRequestParams::new("syntax_help")
                    .with_arguments(arguments.as_object().expect("args object").clone()),
            )
            .await;
        match result {
            Err(ServiceError::McpError(error)) => {
                assert_eq!(error.code.0, -32602, "{label}: {error}");
            }
            other => panic!("{label} must be refused with -32602, got {other:?}"),
        }
    }

    client.cancel().await.expect("session closed");
}

async fn budgeted_platform_list_on(profile: McpProfile) -> (Value, String) {
    budgeted_platform_list(catalog_server(profile)).await
}

/// Same as `shared_platform_listing_is_identical_in_workspace_and_reference_profiles`, which
/// asks the help corpus: the built-in catalog does not fit the budget either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_platform_listing_is_identical_in_both_profiles_on_the_built_in_catalog() {
    let workspace = budgeted_platform_list_on(McpProfile::Workspace).await;
    let reference = budgeted_platform_list_on(McpProfile::Reference).await;

    assert_eq!(workspace, reference);
    assert_eq!(workspace.0["action"], "list_platform");
    assert_eq!(workspace.0["schema_version"], "1");
    assert_eq!(workspace.0["budget_exhausted"], true);
    assert!(workspace.0["shown"].as_u64().unwrap() < workspace.0["total"].as_u64().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_tools_enforce_their_declared_required_params() {
    let ws = stdx::test_temp::tempdir().unwrap();
    assert_required_params_are_enforced(workspace_server(&ws), "workspace").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_tools_need_nothing_the_contract_omits() {
    let ws = stdx::test_temp::tempdir().unwrap();
    assert_no_undeclared_requirements(workspace_server(&ws), "workspace").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reference_tools_need_nothing_the_contract_omits() {
    assert_no_undeclared_requirements(reference_server(), "reference").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reference_tools_enforce_their_declared_required_params() {
    assert_required_params_are_enforced(reference_server(), "reference").await;
}

const UNKNOWN_CONTRACT_FIELD: &str = "__unknown_contract_field__";

/// Build one base argument map per tool/action (and per input branch for action-less
/// tools) so the unknown-field gate reaches every serde input struct in a profile.
fn unknown_field_probes(profile: &Value) -> Vec<(String, Map<String, Value>)> {
    let mut out = Vec::new();
    let tools = profile["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(profile.get("opt_in_tools").and_then(Value::as_array).into_iter().flatten());
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let types: std::collections::HashMap<&str, &str> = tool["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["name"].as_str().unwrap(), p["type"].as_str().unwrap()))
            .collect();
        let actions = tool["actions"].as_array().unwrap();
        if actions.is_empty() {
            let branches: Vec<(&str, Value)> = match name {
                "syntax_help" => vec![
                    ("by_name", json!({"name": "Массив"})),
                    ("by_reference_id", json!({"reference_id": "type::x~digest"})),
                ],
                "symbol_info" => vec![("by_symbol", json!({"symbol": "Массив"}))],
                "references" => vec![("by_symbol", json!({"symbol": "Массив"}))],
                "outline" => vec![("default", json!({"path": "x.bsl"}))],
                "its_help" => vec![("default", json!({"query": "x"}))],
                "event_log" => vec![("default", json!({}))],
                "source_pause" => vec![("default", json!({}))],
                other => panic!(
                    "action-less tool '{other}' has no probe branch in unknown_field_probes; add one"
                ),
            };
            for (branch, base) in branches {
                let mut args = base.as_object().unwrap().clone();
                args.insert(UNKNOWN_CONTRACT_FIELD.into(), json!(1));
                out.push((format!("{name}/{branch}"), args));
            }
            continue;
        }
        for action in actions {
            let action_name = action["name"].as_str().unwrap();
            let mut args = Map::new();
            args.insert("action".into(), json!(action_name));
            for required in action["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                args.insert(required.into(), dummy_for(types[required]));
            }
            for param in tool["params"].as_array().unwrap() {
                let param_name = param["name"].as_str().unwrap();
                if param["required"] == json!(true) && param_name != "action" {
                    args.insert(param_name.into(), dummy_for(types[param_name]));
                }
            }
            args.insert(UNKNOWN_CONTRACT_FIELD.into(), json!(1));
            out.push((format!("{name}/{action_name}"), args));
        }
    }
    out
}

/// Every MCP tool and action in a profile must refuse undeclared parameter keys instead of
/// silently ignoring typos (e.g. `limti=1` or `type=` instead of `type_name=`). Serde runs
/// before tool dispatch, so this also covers tools behind the readiness gate or out-of-process
/// transports without touching external state.
async fn assert_unknown_fields_are_rejected(server: McpServer, profile_key: &str) {
    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(server, server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    let doc = contract::document();
    let profile = &doc["mcp"]["profiles"][profile_key];
    let probes = unknown_field_probes(profile);
    assert!(!probes.is_empty(), "no unknown-field probes built for profile {profile_key}");

    let listed: std::collections::BTreeSet<String> = client
        .list_tools(Default::default())
        .await
        .expect("tools/list")
        .tools
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    let probed: std::collections::BTreeSet<String> =
        probes.iter().map(|(label, _)| label.split('/').next().unwrap().to_string()).collect();
    for tool_name in &listed {
        assert!(
            probed.contains(tool_name),
            "listed tool '{tool_name}' in profile '{profile_key}' was not covered by unknown-field gate"
        );
    }

    for (label, arguments) in probes {
        let tool_name = label.split('/').next().unwrap();
        let call = client
            .call_tool(CallToolRequestParams::new(tool_name.to_owned()).with_arguments(arguments));
        let rejection = match call.await {
            Err(ServiceError::McpError(err)) => {
                assert_eq!(err.code.0, -32602, "{label}: expected -32602, got {err}");
                err.message.to_string()
            }
            Err(other) => panic!("{label}: unexpected transport error {other:?}"),
            Ok(result) => {
                assert_eq!(
                    result.is_error,
                    Some(true),
                    "{label} silently accepted unknown field '{UNKNOWN_CONTRACT_FIELD}'"
                );
                result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .map(|text| text.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        assert!(
            rejection.contains("unknown field") && rejection.contains(UNKNOWN_CONTRACT_FIELD),
            "{label} rejected call for another reason instead of unknown field: {rejection}"
        );
    }

    client.cancel().await.expect("session closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_tools_reject_unknown_fields() {
    let ws = stdx::test_temp::tempdir().unwrap();
    let state =
        SharedState::workspace(ws.path().to_path_buf(), bsl_platform::ProcessPlatform::instance())
            .expect("valid workspace project");
    let server = McpServer::with_gate(
        McpProfile::Workspace,
        state,
        &ToolGate::for_launch(McpProfile::Workspace, &["references".to_owned()]),
    );
    assert_unknown_fields_are_rejected(server, "workspace").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reference_tools_reject_unknown_fields() {
    assert_unknown_fields_are_rejected(catalog_server(McpProfile::Reference), "reference").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_tools_reject_unknown_fields() {
    assert_unknown_fields_are_rejected(catalog_server(McpProfile::Lite), "lite").await;
}

/// Enum and filter parameters across `graph`, `symbol_info`, and `diagnostics` must refuse
/// unrecognized values with JSON-RPC `-32602` instead of silently returning empty results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enum_filter_typos_are_rejected_with_invalid_params() {
    let ws = stdx::test_temp::tempdir().unwrap();
    let module_dir = ws.path().join("CommonModules/Модуль/Ext");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(ws.path().join("bsl-analyzer.toml"), "[source]\nroot = \".\"\n").unwrap();
    std::fs::write(
        module_dir.join("Module.bsl"),
        "&НаСервере\nФункция П() Экспорт\n    Возврат 1;\nКонецФункции\n",
    )
    .unwrap();

    let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(serve_stream(workspace_server(&ws), server_io));
    let client = ().serve(client_io).await.expect("session initialized");

    // Wait for the tiny 1-file graph to finish building so `graph` reaches parameter validation.
    let mut deadline = super::common::Patience::new(
        super::common::STATE_CEILING,
        std::time::Duration::from_millis(100),
    );
    loop {
        let resp = match client
            .call_tool(
                CallToolRequestParams::new("graph")
                    .with_arguments(Map::from_iter([("action".to_owned(), json!("overview"))])),
            )
            .await
        {
            Ok(resp) => resp,
            Err(ServiceError::McpError(err))
                if err.data.as_ref().and_then(|d| d.get("reason")).and_then(Value::as_str)
                    == Some("graph_busy")
                    && deadline.allows() =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
            Err(err) => panic!("graph overview call: {err:?}"),
        };
        let is_loading = resp
            .structured_content
            .as_ref()
            .is_some_and(|v| v.get("status") == Some(&json!("loading")));
        if !is_loading {
            break;
        }
        assert!(deadline.allows(), "1-file graph did not become ready");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let cases: &[(&str, &str, Value, &str)] = &[
        (
            "graph/callers provenance typo",
            "graph",
            json!({"action": "callers", "id": "m", "provenance": ["resolvd"]}),
            "provenance",
        ),
        (
            "graph/callers edge_kinds typo",
            "graph",
            json!({"action": "callers", "id": "m", "edge_kinds": ["cal"]}),
            "edge_kind",
        ),
        (
            "graph/callers detail typo",
            "graph",
            json!({"action": "callers", "id": "m", "detail": "verbose"}),
            "detail",
        ),
        (
            "graph/neighbors dir typo",
            "graph",
            json!({"action": "neighbors", "id": "m", "dir": "sideways"}),
            "dir",
        ),
        (
            "symbol_info include typo",
            "symbol_info",
            json!({"symbol": "Массив", "include": ["signature"]}),
            "include",
        ),
        (
            "symbol_info locale typo",
            "symbol_info",
            json!({"symbol": "Массив", "locale": "de"}),
            "locale",
        ),
        (
            "diagnostics/file codes typo",
            "diagnostics",
            json!({"action": "file", "path": "CommonModules/Модуль/Ext/Module.bsl", "codes": ["SelfAsign"]}),
            "SelfAsign",
        ),
        (
            "diagnostics/file min_severity typo",
            "diagnostics",
            json!({"action": "file", "path": "CommonModules/Модуль/Ext/Module.bsl", "min_severity": "bogus"}),
            "min_severity",
        ),
        (
            "diagnostics/file detail typo",
            "diagnostics",
            json!({"action": "file", "path": "CommonModules/Модуль/Ext/Module.bsl", "detail": "verbose"}),
            "detail",
        ),
        (
            "diagnostics/snippet codes typo",
            "diagnostics",
            json!({"action": "snippet", "code": "А = 1;", "codes": ["SelfAsign"]}),
            "SelfAsign",
        ),
        (
            "diagnostics/snippet min_severity typo",
            "diagnostics",
            json!({"action": "snippet", "code": "А = 1;", "min_severity": "bogus"}),
            "min_severity",
        ),
        (
            "diagnostics/snippet detail typo",
            "diagnostics",
            json!({"action": "snippet", "code": "А = 1;", "detail": "verbose"}),
            "detail",
        ),
        (
            "diagnostics/workspace codes typo",
            "diagnostics",
            json!({"action": "workspace", "codes": ["SelfAsign"]}),
            "SelfAsign",
        ),
        (
            "diagnostics/workspace min_severity typo",
            "diagnostics",
            json!({"action": "workspace", "min_severity": "bogus"}),
            "min_severity",
        ),
    ];

    for (label, tool, arguments, expected_fragment) in cases {
        let result = client
            .call_tool(
                CallToolRequestParams::new((*tool).to_owned())
                    .with_arguments(arguments.as_object().unwrap().clone()),
            )
            .await;
        match result {
            Err(ServiceError::McpError(err)) => {
                assert_eq!(err.code.0, -32602, "{label}: expected -32602, got {err}");
                assert!(
                    err.message.contains(expected_fragment),
                    "{label}: expected error mentioning '{expected_fragment}', got '{}'",
                    err.message
                );
            }
            other => panic!("{label} must be refused with -32602, got {other:?}"),
        }
    }

    // Positive control: `diagnostics catalog` keeps its lookup-table `unknown_codes` contract.
    let catalog = client
        .call_tool(CallToolRequestParams::new("diagnostics").with_arguments(
            json!({"action": "catalog", "codes": ["SelfAsign"]}).as_object().unwrap().clone(),
        ))
        .await
        .expect("diagnostics catalog reports unknown_codes rather than failing");
    let body = catalog.structured_content.expect("catalog structuredContent");
    assert_eq!(body["unknown_codes"], json!(["SelfAsign"]));

    client.cancel().await.expect("session closed");
}
