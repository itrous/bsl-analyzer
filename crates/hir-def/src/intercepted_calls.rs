//! `ПродолжитьВызов` of an `&Вместо` interceptor as a call of the method it replaces.

use syntax::TextRange;

use crate::{
    call_graph::{
        CallEdge, CallTarget, CallerId, EdgeKind, EdgeProvenance, ModuleCallSummary, ResolvedTarget,
    },
    configs::ConfigsDatabase,
    hir::Expr,
    item_tree::{AnnotationKind, ItemTree},
    name::Name,
    weaving::{interceptor_target, is_proceed_with_call, InterceptionKind},
    DefDatabase, MethodId, MethodKey, ModuleBodies, ModuleId,
};

fn live_proceed_call_ranges<'a>(
    body: &'a crate::body::Body,
    source_map: crate::body::SourceMapAt<'a>,
    env_scope: crate::common_module_ref::EnvScope,
) -> impl Iterator<Item = TextRange> + 'a {
    let dead_filter = crate::call_graph::DeadExprFilter::new(body, env_scope);
    body.exprs_iter().filter_map(move |(expr_id, expr)| {
        if dead_filter.is_dead(expr_id) {
            return None;
        }
        let Expr::Call { callee, .. } = expr else { return None };
        let Expr::Path(name) = body.expr_idx(*callee) else { return None };
        is_proceed_with_call(name.as_str())
            .then(|| source_map.expr_range(expr_id).unwrap_or(TextRange::empty(0.into())))
    })
}

/// Append the `ПродолжитьВызов` calls of the module's `&Вместо` interceptors. Only a module
/// that carries the annotation reads its syntax tree: the item tree keeps the annotation, not
/// its target.
pub fn collect_intercepted_calls(
    db: &dyn DefDatabase,
    module: ModuleId,
    item_tree: &ItemTree,
    bodies: &ModuleBodies,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut around = item_tree
        .methods()
        .filter(|method| method.annotations().iter().any(|a| a.kind == AnnotationKind::Instead))
        .peekable();
    if around.peek().is_none() {
        return;
    }
    let parse = db.parse(module.file_id);
    for method in around {
        let (range, is_function) = (method.source_range(), method.is_function());
        let node = crate::symbol_tree::method_node_at(&parse, range, is_function);
        let interception = node.as_ref().and_then(interceptor_target);
        let Some(interception) = interception.filter(|i| i.kind == InterceptionKind::Around) else {
            continue;
        };
        let Some(lowered) = bodies.lower_result(method.key()) else { continue };
        let env_scope = bodies.method_env_scope(method.key());
        for range in live_proceed_call_ranges(lowered.body(), lowered.source_map(), env_scope) {
            call_edges.push(CallEdge {
                caller: CallerId::Method(method.key()),
                target: CallTarget::InterceptedMethod {
                    method_name: Name::new(&interception.target),
                },
                kind: EdgeKind::DirectQualifiedModule,
                range,
            });
        }
    }
}

/// Whether `slice` must be verified as an interceptor's `ПродолжитьВызов` / `ProceedWithCall`
/// call rather than by substring name matching.
///
/// Any slice starting with `ПродолжитьВызов` / `ProceedWithCall` goes through full-file
/// interceptor verification unless its non-trivia tokens form a qualified call on a receiver
/// with that name (`ProceedWithCall.Method(...)` or `ProceedWithCall[i].Method(...)`).
/// Truncated or commented prefixes (such as `ПродолжитьВызов // Цель метода`) therefore never
/// fall through to substring matching.
pub fn slice_requires_proceed_verification(slice: &str) -> bool {
    let trimmed = slice.trim_start();
    let ident_end =
        trimmed.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(trimmed.len());
    if !is_proceed_with_call(&trimmed[..ident_end]) {
        return false;
    }
    let tokens: Vec<_> =
        lexer::tokenize(trimmed).into_iter().filter(|t| !t.kind.is_trivia()).collect();
    let Some(first) = tokens.first() else {
        return false;
    };
    if first.kind != lexer::TokenKind::Ident || !is_proceed_with_call(&first.text) {
        return false;
    }
    let is_qualified_call =
        matches!(
            tokens.get(1).map(|t| t.kind),
            Some(lexer::TokenKind::Dot | lexer::TokenKind::LBracket)
        ) && matches!(tokens.last().map(|t| t.kind), Some(lexer::TokenKind::RParen));
    !is_qualified_call
}

/// Whether `file_text` still parses a single `&Вместо("<expected_target>")` method at exact
/// `method_range` whose lowered live `ПродолжитьВызов` / `ProceedWithCall` calls cover every
/// file-relative byte range in `call_ranges`.
///
/// Parses the full file rather than only the method slice so edits before `method_range.start()`
/// (such as commenting out an annotation) cannot hide behind the slice boundary, and shares
/// `method_node_at`, `interceptor_target`, and [`live_proceed_call_ranges`] with
/// [`collect_intercepted_calls`].
pub fn confirm_around_proceed_call_sites(
    file_text: &str,
    method_range: TextRange,
    expected_target: &str,
    call_ranges: &[TextRange],
) -> bool {
    if call_ranges.is_empty() {
        return false;
    }
    let parse = parser::parse(file_text);
    let Some((method_node, is_function)) =
        crate::symbol_tree::method_node_at(&parse, method_range, false)
            .map(|n| (n, false))
            .or_else(|| {
                crate::symbol_tree::method_node_at(&parse, method_range, true).map(|n| (n, true))
            })
    else {
        return false;
    };
    let Some(interception) =
        interceptor_target(&method_node).filter(|i| i.kind == InterceptionKind::Around)
    else {
        return false;
    };
    if !stdx::case::eq_ignore_case(&interception.target, expected_target) {
        return false;
    }
    let scopes = crate::module_item_scopes::ModuleItemScopes::collect(&parse.syntax_node());
    let base = crate::MethodOffset::new(method_range.start());
    let env_scope = scopes.method_env_scope(base);
    let detached = crate::method_syntax::detach(&method_node);
    let lowered = crate::body::lower::lower_method_with_externals(&detached, is_function, None);
    let source_map = crate::body::SourceMapAt::new(&lowered.source_map, base);
    let ranges: Vec<TextRange> =
        live_proceed_call_ranges(&lowered.body, source_map, env_scope).collect();
    call_ranges.iter().all(|expected| ranges.contains(expected))
}

/// The original need not be exported, as in the inference of the call: a form or object
/// handler never is, and extensions intercept those. `find` answers a lookup in the extended
/// module, so the Salsa fold and the graph index share this rule.
fn original_method(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    find: impl FnOnce(ModuleId) -> Option<MethodKey>,
) -> Option<MethodId> {
    let extended = ModuleId::new(db.extended_module_file(module.file_id)?);
    find(extended).map(|local_id| MethodId { module: extended, local_id })
}

pub(crate) fn resolve_intercepted_call(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    call: &CallEdge,
    find: impl FnOnce(ModuleId) -> Option<MethodKey>,
) -> (ResolvedTarget, EdgeProvenance, EdgeKind) {
    match original_method(db, module, find) {
        Some(original) => (ResolvedTarget::Method(original), EdgeProvenance::Resolved, call.kind),
        None => {
            (ResolvedTarget::Unresolved(call.target.clone()), EdgeProvenance::Unresolved, call.kind)
        }
    }
}

/// The calls whose original is missing, for the reverse index. Each is recorded against the
/// interceptor's own module: it has the scope of the module it extends, and that module may
/// not have a body yet.
pub(crate) fn unanswered_intercepted_calls(
    db: &dyn ConfigsDatabase,
    module: ModuleId,
    summary: &ModuleCallSummary,
    find: impl Fn(ModuleId, &Name) -> Option<MethodKey>,
) -> Vec<(ModuleId, String)> {
    let calls = summary.call_edges.iter().filter_map(|edge| match &edge.target {
        CallTarget::InterceptedMethod { method_name } => Some(method_name),
        _ => None,
    });
    calls
        .filter(|name| !name.as_str().is_empty() && !name.as_str().contains('\0'))
        .filter(|name| original_method(db, module, |extended| find(extended, name)).is_none())
        .map(|name| (module, stdx::case::fold_lower_per_char(name.as_str())))
        .collect()
}
