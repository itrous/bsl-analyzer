use rustc_hash::FxHashMap;
use stdx::case::CaseExt;
use vfs::FileId;

use hir::graph_index::{encode_scope, BatchQueryRefs, GraphRowEncoder};
use hir::{GraphNode, ModuleId, ModuleKey};

use super::module_key_for_path;

/// Folded durable scope for a common or manager module path. Used for reverse references
/// captured from semantic qualified calls when the called module has no body
/// path yet; Unicode case folding must happen in Rust rather than SQLite `lower()`.
pub fn folded_scope_for_path(path: &str) -> Option<String> {
    match module_key_for_path(path)? {
        ModuleKey::Common { name } => Some(format!("common/{}", name.fold_lower())),
        ModuleKey::Manager { mdo_type, name } => {
            Some(format!("manager/{}/{}", mdo_type.english_name(), name.fold_lower()))
        }
        _ => None,
    }
}

pub(super) fn encode_unresolved_calls(
    unresolved: Vec<(ModuleId, ModuleId, String)>,
    unresolved_without_body: Vec<(ModuleId, String, String)>,
    paths: &FxHashMap<FileId, String>,
    out: &mut Vec<(String, String, String)>,
) {
    let scope_of = |m: ModuleId| -> Option<String> {
        paths.get(&m.file_id).and_then(|p| module_key_for_path(p)).map(|k| encode_scope(&k))
    };
    for (caller, target, method_lower) in unresolved {
        if let (Some(scope), Some(file)) = (scope_of(target), paths.get(&caller.file_id)) {
            out.push((scope, method_lower, file.clone()));
        }
    }
    for (caller, scope, method_lower) in unresolved_without_body {
        if let Some(file) = paths.get(&caller.file_id) {
            out.push((scope, method_lower, file.clone()));
        }
    }
}

pub(super) fn encode_dynamic_queries(
    query_refs: &BatchQueryRefs,
    encoder: &GraphRowEncoder<'_>,
    paths: &FxHashMap<FileId, String>,
    out: &mut Vec<(String, String)>,
) {
    for node in query_refs.dynamic_query_nodes() {
        let module = match node {
            GraphNode::Method(m) => m.module,
            GraphNode::ModuleCode(m) => *m,
            _ => continue,
        };
        if let Some(file) = paths.get(&module.file_id) {
            out.push((encoder.node_row(node).id, file.clone()));
        }
    }
}

pub(super) fn encode_dynamic_calls(
    calls: Vec<(GraphNode, ModuleId, String, u32)>,
    encoder: &GraphRowEncoder<'_>,
    paths: &FxHashMap<FileId, String>,
    out: &mut Vec<(String, String, String, u32)>,
) {
    for (caller_node, caller_mod, method_lower, count) in calls {
        if let Some(file) = paths.get(&caller_mod.file_id) {
            out.push((encoder.node_row(&caller_node).id, method_lower, file.clone(), count));
        }
    }
}
