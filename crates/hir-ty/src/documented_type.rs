//! Types of expressions once the documentation of the enclosing method is taken into account.

use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use dataflow::reaching_defs::{DefSite, StatementReadIndex};
use hir_def::body::events::EvalPoint;
use hir_def::hir::Expr;
use hir_def::{DefWithBodyId, ExprId, MethodId, MethodIdInput, ModuleId};
use rustc_hash::FxHashSet;
use stdx::case::eq_ignore_case;
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;

/// The subset of `exprs` in `owner` that hold an object of the platform type with the given
/// Russian and English names.
///
/// Inference answers first. It gives a parameter no type inside the method's own body, so a
/// parameter still holding the caller's value takes the type its documentation declares.
/// Reaching definitions are solved at most once for the whole body, and only when at least one
/// candidate reads a parameter whose documented type matches `names`.
pub fn platform_object_exprs(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    exprs: &[ExprId],
    names: [&str; 2],
) -> FxHashSet<ExprId> {
    if exprs.is_empty() {
        return FxHashSet::default();
    }
    let is_named = |ty: TypeId| is_named_platform_object(db, ty, names);
    let infer = crate::infer::infer_owner(db, file_id, owner);
    let unknown = db.unknown();

    let mut matched = FxHashSet::default();
    let mut unresolved = Vec::new();
    for &expr in exprs {
        match infer.type_id_of_expr(expr).filter(|&ty| ty != unknown) {
            Some(ty) => {
                if is_named(ty) {
                    matched.insert(expr);
                }
            }
            None => unresolved.push(expr),
        }
    }
    if unresolved.is_empty() {
        return matched;
    }

    let DefWithBodyId::Method(local_id) = owner else { return matched };
    let method = MethodId { module: ModuleId::new(file_id), local_id };
    let Some(symbol) = db.interface_method(method) else { return matched };
    if symbol.docs.is_none() {
        return matched;
    }
    let signature =
        crate::method_resolution::materialise_signature(db, &symbol, db.map_key_types_enabled());
    let matching_params: FxHashSet<usize> = signature
        .params
        .iter()
        .enumerate()
        .filter_map(|(idx, &ty)| is_named(ty).then_some(idx))
        .collect();
    if matching_params.is_empty() {
        return matched;
    }

    let input = MethodIdInput::new(db, method);
    let body = db.method_body_ref(input);
    let param_candidates: Vec<(ExprId, &str)> = unresolved
        .into_iter()
        .filter_map(|expr| {
            let Expr::Path(name) = body.expr(expr) else { return None };
            let index = body.params().position(|param| {
                eq_ignore_case(body.binding(param).name.as_str(), name.as_str())
            })?;
            matching_params.contains(&index).then_some((expr, name.as_str()))
        })
        .collect();
    if param_candidates.is_empty() {
        return matched;
    }

    let flow = BodyFlow::for_method(db, input, body);
    let Some(reaching) = flow.executable_reaching_defs(db) else { return matched };
    let read_index = StatementReadIndex::new(Arc::clone(&reaching));
    let events = flow.events(db);
    for (expr, name) in param_candidates {
        let defs = match events.point_of(expr) {
            Some(EvalPoint::Stmt(stmt)) => read_index.before(name, stmt),
            Some(EvalPoint::Header(header)) => reaching.defs_for_var_at_header(name, header),
            None => None,
        };
        if defs.is_some_and(|defs| {
            !defs.is_empty() && defs.iter().all(|def| matches!(def.def_site, DefSite::Parameter(_)))
        }) {
            matched.insert(expr);
        }
    }
    matched
}

fn is_named_platform_object(db: &dyn HirDatabase, ty: TypeId, names: [&str; 2]) -> bool {
    match db.lookup_type(ty) {
        TypeKind::PlatformObject(facet) => {
            names.iter().any(|name| eq_ignore_case(&facet.name, name))
        }
        TypeKind::Union(members) => {
            let mut saw_object = false;
            for &member in members.iter() {
                match db.lookup_type(member) {
                    TypeKind::Undefined | TypeKind::Null => {}
                    TypeKind::PlatformObject(facet)
                        if names.iter().any(|name| eq_ignore_case(&facet.name, name)) =>
                    {
                        saw_object = true;
                    }
                    _ => return false,
                }
            }
            saw_object
        }
        _ => false,
    }
}
