//! Version only the private workspace's tool schemas. The ordinary and
//! documentation actions keep the public contracts of the base daemon.

use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{json, Value};

use crate::{McpServer, ToolRouter};

pub(crate) fn version(tool: &str) -> Option<&'static str> {
    match tool {
        "search" => Some("12"),
        "graph" => Some("38"),
        "symbol_info" => Some("2"),
        "references" => Some("3"),
        _ => None,
    }
}

fn coverage() -> Value {
    json!({
        "type":"object", "required":["kind","status"],
        "properties":{
            "kind":{"enum":["graph","lexical","semantic","hybrid"]},
            "status":{"enum":["complete","partial"]}, "reason":{"type":"string"}
        },
        "if":{"properties":{"status":{"const":"partial"}}},"then":{"required":["reason"]}
    })
}

pub(crate) fn configure(router: &mut ToolRouter<McpServer>) {
    for name in ["graph", "search", "symbol_info", "references"] {
        let Some(route) = router.map.get_mut(name) else { continue };
        let Some(output) = route.attr.output_schema.as_mut() else { continue };
        let schema = Arc::make_mut(output);
        let props = schema.entry("properties").or_insert_with(|| json!({}));
        props["coverage"] = coverage();
        let origin = json!({"enum":["shared","session"]});
        let item = json!({"type":"object","properties":{"origin":origin},"required":["origin"]});
        match name {
            "search" => {
                let nonnegative = json!({"type":"integer","minimum":0});
                props["worktree_vectors"] = json!({
                    "type":"object","required":["documents","embedded","requests","bytes"],
                    "properties":{"documents":nonnegative,"embedded":nonnegative,
                        "requests":nonnegative,"bytes":nonnegative,"reason":{"type":"string"}}
                });
                let defs = schema.get_mut("$defs").expect("search schema definitions");
                defs["CodeHitSchema"]["properties"]["origin"] = origin;
                defs["CodeHitSchema"]["required"] = json!(["origin"]);
                // Only code hits introduce the coverage and billing fields. The
                // documentation and the not-ready alternatives are unchanged.
                defs["SearchHits"]["required"]
                    .as_array_mut()
                    .expect("search hit envelope")
                    .extend([json!("coverage"), json!("worktree_vectors")]);
                defs["SearchCodeSchemaVersion"]["enum"] = json!(["11"]);
                defs["StatusSchemaVersion"]["enum"] = json!(["5"]);
            }
            "graph" => {
                let array = json!({"type":"array","items":item});
                props["result"] = json!({"type":"object","properties":{
                    "node":item,"root":item,"candidates":array,"items":{"type":"array","items":{
                        "if":{"required":["source"]},"then":item
                    }},
                    "nodes":{"if":{"type":"array"},"then":array},
                    "edges":{"if":{"type":"array"},"then":array},"top_by_centrality":array
                }});
                props["worktree"] = json!({"type":"object"});
                props["schema_version"] = json!({"const":"38"});
                schema.insert("if".into(), json!({"required":["result"]}));
                schema.insert("then".into(), json!({"required":["coverage"]}));
            }
            "symbol_info" => {
                props["candidates"] = json!({"items":item});
                props["usages"] = json!({"properties":{"origin":origin,"coverage":coverage(),
                    "top_modules":{"items":item}}});
                if let Some(defs) = schema.get_mut("$defs") {
                    defs["SchemaVersion"] = json!({"const":"2"});
                }
            }
            _ => {
                props["lookup"] = json!({"properties":{"candidates":{"items":item}}});
                let defs = schema.get_mut("$defs").expect("references output variants");
                defs["ReferencesResponse"]["properties"]["schema_version"] = json!({"const":"3"});
            }
        }
    }
}

pub(crate) fn stamp(tool: &str, result: &mut CallToolResult) {
    let Some(body) = result.structured_content.as_mut() else { return };
    let schema = match tool {
        "search" if body["action"] == "search_code" => "11",
        "search" if body["action"] == "status" => "5",
        "graph" if body.get("schema_version").is_some() => "38",
        "symbol_info" => "2",
        "references" if body.get("outcome").is_some() => "3",
        _ => return,
    };
    if body.get("schema_version").is_none() || body["schema_version"] == schema {
        return;
    }
    body["schema_version"] = json!(schema);
    if tool == "graph" {
        body["id_format"]["session_method"] =
            json!("worktree/<session>/<generation>/<file>/<byte>/<method>");
        body["worktree"] = json!({"coverage":coverage(), "origin":["shared","session"],
            "ids":"Session method ids expire at the next generation or disconnect.",
            "scope":"Verified method declarations and calls between changed modules only. Shared methods can lack edges. Module nodes and member lists are outside this projection."});
    }
    result.content =
        vec![ContentBlock::text(serde_json::to_string(body).expect("JSON serializes"))];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contract,
        indexing::{Indexing, Kind, State, Target},
        McpProfile,
    };

    #[test]
    fn worktree_contract_tracks_the_session_router_and_rejects_unqualified_results() {
        let mut router = McpServer::profile_router(McpProfile::Workspace);
        let ordinary = router.clone();
        configure(&mut router);
        let document = contract::worktree_document();
        let profile = &document["mcp"]["profiles"]["workspace"];
        for tool in ["graph", "search", "symbol_info", "references"] {
            let entry = ["tools", "opt_in_tools"]
                .into_iter()
                .flat_map(|key| profile[key].as_array().unwrap())
                .find(|entry| entry["name"] == tool)
                .unwrap();
            let output = router.map[tool].attr.output_schema.as_deref().unwrap();
            let bytes = serde_json::to_vec(output).unwrap();
            assert_eq!(entry["output_schema_version"], version(tool).unwrap());
            assert_eq!(
                entry["output_schema_fingerprint"],
                format!("blake3:{}", blake3::hash(&bytes).to_hex())
            );
            assert_ne!(ordinary.map[tool].attr.output_schema.as_deref().unwrap(), output);
            let schema = Value::Object(output.clone());
            let validator = jsonschema::validator_for(&schema).unwrap();
            let mut answer = match tool {
                "graph" => json!({"result":{"candidates":[{"origin":"shared"}]},
                    "coverage":{"kind":"graph","status":"partial","reason":"limited"}}),
                "search" => json!({
                    "action":"search_code","schema_version":"11",
                    "indexing":Indexing::single(Target::new(Kind::Lexical,State::Ready,None)),
                    "hits":[{"symbol":"A","origin":"session"}],"shown":1,"total":1,
                    "coverage":{"kind":"hybrid","status":"partial","reason":"no_provider"},
                    "worktree_vectors":{"documents":1,"embedded":0,"requests":0,"bytes":0}
                }),
                _ => continue,
            };
            assert!(validator.is_valid(&answer), "{answer}");
            let item = if tool == "graph" {
                &mut answer["result"]["candidates"][0]
            } else {
                &mut answer["hits"][0]
            };
            item.as_object_mut().unwrap().remove("origin");
            assert!(!validator.is_valid(&answer));
            if tool == "graph" {
                answer["result"]["candidates"] = json!([]);
            } else {
                answer["hits"] = json!([]);
            }
            assert!(validator.is_valid(&answer));
            answer["coverage"].as_object_mut().unwrap().remove("reason");
            assert!(!validator.is_valid(&answer));
            answer.as_object_mut().unwrap().remove("coverage");
            assert!(!validator.is_valid(&answer));
        }
    }
}
