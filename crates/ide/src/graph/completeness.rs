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

/// Whether `method_src` is a single `&Вместо("<expected_target>")` interceptor whose body
/// contains a bare `ПродолжитьВызов` / `ProceedWithCall` call expression at every byte span
/// in `relative_spans` (relative to the start of `method_src`).
///
/// Used by call-site freshness checks so `ПродолжитьВызов` confirms an edge only when the
/// stored spans still cut real bare `ПродолжитьВызов(...)` call expressions (not comments,
/// string literals, or field calls) inside an `&Вместо` method targeting `expected_target`.
pub fn confirm_around_proceed_call_sites(
    method_src: &str,
    expected_target: &str,
    relative_spans: &[(u32, u32)],
) -> bool {
    if relative_spans.is_empty() {
        return false;
    }
    let parse = parser::parse(method_src);
    let mut methods = parse.syntax_node().children().filter(|node| {
        matches!(node.kind(), syntax::SyntaxKind::PROCEDURE_DEF | syntax::SyntaxKind::FUNCTION_DEF)
    });
    let Some(method) = methods.next() else {
        return false;
    };
    if methods.next().is_some() {
        return false;
    }
    let Some(interception) = hir::interceptor_target(&method) else {
        return false;
    };
    if interception.kind != hir::InterceptionKind::Around
        || !stdx::case::eq_ignore_case(&interception.target, expected_target)
    {
        return false;
    }
    let proceed_ranges: Vec<syntax::TextRange> = method
        .descendants()
        .filter(|node| node.kind() == syntax::SyntaxKind::CALL_EXPR)
        .filter(is_bare_proceed_call_node)
        .map(|call| call.text_range())
        .collect();
    relative_spans.iter().all(|&(start, end)| {
        let expected = syntax::TextRange::new(start.into(), end.into());
        proceed_ranges.contains(&expected)
    })
}

fn is_bare_proceed_call_node(call: &syntax::SyntaxNode) -> bool {
    let Some(callee) = call.children().next() else {
        return false;
    };
    let actual = if callee.kind() == syntax::SyntaxKind::EXPR {
        callee.children().next().unwrap_or(callee)
    } else {
        callee
    };
    if actual.kind() != syntax::SyntaxKind::IDENT {
        return false;
    }
    actual
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == syntax::SyntaxKind::IDENT)
        .is_some_and(|tok| hir::is_proceed_with_call(tok.text()))
}

/// Whether `ext_path` (under an extension root in `roots`) pairs structurally with
/// `base_path` (under the base configuration root in `roots`), comparing path components
/// case-insensitively so mixed-case configuration/extension trees match.
pub fn extension_module_pairs_with_base(
    roots: &[(Option<String>, std::path::PathBuf)],
    ext_path: &std::path::Path,
    base_path: &std::path::Path,
    tree: &dyn bsl_conventions::DirTree,
) -> bool {
    let Some(paired) = hir::pair_base_module_path_in(roots, ext_path, tree) else {
        return false;
    };
    paths_eq_ignore_case(&paired, base_path)
}

fn paths_eq_ignore_case(a: &std::path::Path, b: &std::path::Path) -> bool {
    let mut ca = a.components();
    let mut cb = b.components();
    loop {
        match (ca.next(), cb.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                if !stdx::case::eq_ignore_case(
                    &x.as_os_str().to_string_lossy(),
                    &y.as_os_str().to_string_lossy(),
                ) {
                    return false;
                }
            }
            _ => return false,
        }
    }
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
