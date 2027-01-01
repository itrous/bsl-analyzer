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
        let (body, source_map) = (lowered.body(), lowered.source_map());
        let dead_filter =
            crate::call_graph::DeadExprFilter::new(body, bodies.method_env_scope(method.key()));
        for (expr_id, expr) in body.exprs_iter() {
            if dead_filter.is_dead(expr_id) {
                continue;
            }
            let Expr::Call { callee, .. } = expr else { continue };
            let Expr::Path(name) = body.expr_idx(*callee) else { continue };
            if is_proceed_with_call(name.as_str()) {
                call_edges.push(CallEdge {
                    caller: CallerId::Method(method.key()),
                    target: CallTarget::InterceptedMethod {
                        method_name: Name::new(&interception.target),
                    },
                    kind: EdgeKind::DirectQualifiedModule,
                    range: source_map.expr_range(expr_id).unwrap_or(TextRange::empty(0.into())),
                });
            }
        }
    }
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
