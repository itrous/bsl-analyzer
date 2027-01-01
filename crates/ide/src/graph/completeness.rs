use rustc_hash::FxHashMap;
use vfs::FileId;

use hir::graph_index::{encode_folded_scope, BatchQueryRefs, GraphRowEncoder};
use hir::{GraphNode, ModuleId};

use super::{module_key_for_path, scope_for_path};

/// The scope the reverse index keeps an unresolved call under. Only an interceptor calls into
/// a module the metadata index does not key by name (a form, a command), and such modules
/// share one scope: a lookup by method name may then return an interceptor of a namesake in
/// another form, which costs a needless reprojection and never misses one.
pub fn reference_scope_for_path(path: &str) -> String {
    scope_for_path(path).unwrap_or_else(|| "file".to_owned())
}

/// If `method_src` is a single BSL method decorated with `&Вместо("<target>")` / `&Instead` /
/// `&Around`, returns `<target>`. Used by call-site freshness checks so `ПродолжитьВызов`
/// confirms an edge only when the caller still intercepts that edge's target.
pub fn around_interceptor_target_in_source(method_src: &str) -> Option<String> {
    let parse = parser::parse(method_src);
    let mut methods = parse.syntax_node().children().filter(|node| {
        matches!(node.kind(), syntax::SyntaxKind::PROCEDURE_DEF | syntax::SyntaxKind::FUNCTION_DEF)
    });
    let method = methods.next()?;
    if methods.next().is_some() {
        return None;
    }
    let interception = hir::interceptor_target(&method)?;
    (interception.kind == hir::InterceptionKind::Around).then_some(interception.target)
}

/// Folded durable scope for a common or manager module path. Used for reverse references
/// captured from semantic qualified calls; delegates NFC normalization and wire formatting
/// to [`encode_folded_scope`].
pub fn folded_scope_for_path(path: &str) -> Option<String> {
    module_key_for_path(path).and_then(|k| encode_folded_scope(&k))
}

pub(super) fn encode_unresolved_calls(
    unresolved: Vec<(ModuleId, ModuleId, String)>,
    unresolved_without_body: Vec<(ModuleId, String, String)>,
    paths: &FxHashMap<FileId, String>,
    out: &mut Vec<(String, String, String)>,
) {
    let scope_of = |path: &String| {
        folded_scope_for_path(path).unwrap_or_else(|| reference_scope_for_path(path))
    };
    for (caller, target, method_lower) in unresolved {
        if let (Some(target), Some(file)) = (paths.get(&target.file_id), paths.get(&caller.file_id))
        {
            out.push((scope_of(target), method_lower, file.clone()));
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
