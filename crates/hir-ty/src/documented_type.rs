//! The type a read has once the documentation of the method is taken into account.

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::hir::Expr;
use hir_def::{DefWithBodyId, ExprId, MethodId, MethodIdInput, ModuleId};
use stdx::case::eq_ignore_case;
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use dataflow::reaching_defs::DefSite;

/// Whether `expr` of the body `owner` holds an object of the platform type with the given
/// Russian and English names.
///
/// Inference answers first. It gives a parameter no type inside the method's own body, so a
/// parameter still holding the caller's value takes the type its documentation declares.
pub fn is_platform_object(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    expr: ExprId,
    names: [&str; 2],
) -> bool {
    let is_named = |ty: TypeId| {
        matches!(db.lookup_type(ty), TypeKind::PlatformObject(facet)
            if names.iter().any(|name| eq_ignore_case(&facet.name, name)))
    };
    let inferred = crate::infer::infer_owner(db, file_id, owner).type_id_of_expr(expr);
    match inferred.filter(|&ty| ty != db.unknown()) {
        Some(ty) => is_named(ty),
        None => documented_parameter_type(db, file_id, owner, expr).is_some_and(is_named),
    }
}

/// The documented type of the parameter `expr` reads, while it holds what the caller passed.
fn documented_parameter_type(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    expr: ExprId,
) -> Option<TypeId> {
    let DefWithBodyId::Method(local_id) = owner else { return None };
    let method = MethodId { module: ModuleId::new(file_id), local_id };
    let symbol = db.interface_method(method)?;
    symbol.docs.as_ref()?;
    let input = MethodIdInput::new(db, method);
    let body = db.method_body_ref(input);
    let Expr::Path(name) = body.expr(expr) else { return None };
    let index = body
        .params()
        .position(|param| eq_ignore_case(body.binding(param).name.as_str(), name.as_str()))?;

    let stmt = body.enclosing_stmt(expr)?;
    let definitions = BodyFlow::for_method(db, input, body)
        .executable_reaching_defs(db)?
        .defs_for_var_at_stmt(name.as_str(), stmt)?;
    let from_caller = !definitions.is_empty()
        && definitions.iter().all(|def| matches!(def.def_site, DefSite::Parameter(_)));
    if !from_caller {
        return None;
    }
    let signature =
        crate::method_resolution::materialise_signature(db, &symbol, db.map_key_types_enabled());
    signature.params.get(index).copied()
}
