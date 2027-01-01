use std::sync::Arc;

use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use cfg_types::{BindingId, IdConversion};
use hir_def::effective_module::EffectiveModuleId;
use hir_def::hir::{Expr, StmtIdx};
use hir_def::weaving::WeavingModuleId;
use hir_def::{DefWithBodyId, ExprId, MethodId, MethodIdInput, ModuleId, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::arg_diagnostics::{proven_expr_type, DocumentedValues};
use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{
    infer_effective_owner, infer_weaving_owner, is_proven_non_indexable, module_variable_names,
    value_may_hold_open_result_with_index, CallArgBinding, InferOwnerResult,
};

/// An index expression `base[index]` whose receiver is proven not to support indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonIndexableAccess {
    pub expr: ExprId,
    pub receiver_ty: TypeId,
}

/// Checks a single body (method or module-level code) for `base[index]` accesses on
/// types proven not to support indexing. Routes through an extension's effective or
/// weaving context when present and runs post-narrowing with indexed reaching-defs
/// lookups (linear per body).
pub fn non_indexable_accesses<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<WeavingModuleId<'db>>,
) -> Vec<NonIndexableAccess> {
    let module_id = ModuleId::new(file_id);
    if let Some(eid) = effective {
        if eid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        if !body.exprs_iter().any(|(_, e)| matches!(e, Expr::Index { .. })) {
            return Vec::new();
        }
        let infer = infer_effective_owner(db, eid, owner, body);
        let flow = BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)));
        return non_indexable_accesses_for_body(
            db,
            file_id,
            owner,
            &flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.binding_types(),
            infer.dead_stmts(),
            infer.uncompiled_stmts(),
            infer.open_result_calls(),
            Some(&infer),
        );
    }
    if let Some(wid) = weaving {
        if wid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = db.module_bodies_ref(module_id);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        if !body.exprs_iter().any(|(_, e)| matches!(e, Expr::Index { .. })) {
            return Vec::new();
        }
        let infer = infer_weaving_owner(db, wid, owner, body);
        let flow = match owner {
            DefWithBodyId::Method(local_id) => BodyFlow::for_method(
                db,
                MethodIdInput::new(db, MethodId { module: module_id, local_id }),
                body,
            ),
            DefWithBodyId::ModuleCode => BodyFlow::for_module_code(db, file_id, body),
        };
        return non_indexable_accesses_for_body(
            db,
            file_id,
            owner,
            &flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.binding_types(),
            infer.dead_stmts(),
            infer.uncompiled_stmts(),
            infer.open_result_calls(),
            Some(&infer),
        );
    }
    match owner {
        DefWithBodyId::Method(local_id) => {
            let method = MethodId { module: module_id, local_id };
            let input = MethodIdInput::new(db, method);
            let body = db.method_body_ref(input);
            if !body.exprs_iter().any(|(_, e)| matches!(e, Expr::Index { .. })) {
                return Vec::new();
            }
            let infer = db.infer_method_ref(input);
            if infer.owner_is_dead {
                return Vec::new();
            }
            let flow = BodyFlow::for_method(db, input, body);
            non_indexable_accesses_for_body(
                db,
                file_id,
                owner,
                &flow,
                &infer.call_arg_bindings,
                &infer.expr_types,
                &infer.binding_types,
                &infer.dead_stmts,
                &infer.uncompiled_stmts,
                &infer.open_result_calls,
                None,
            )
        }
        DefWithBodyId::ModuleCode => {
            let module_bodies = db.module_bodies_ref(module_id);
            let Some(body) = module_bodies.module_code_arc() else {
                return Vec::new();
            };
            if !body.exprs_iter().any(|(_, e)| matches!(e, Expr::Index { .. })) {
                return Vec::new();
            }
            let infer = db.infer_module_code_ref(file_id);
            let flow = BodyFlow::for_module_code(db, file_id, body);
            non_indexable_accesses_for_body(
                db,
                file_id,
                owner,
                &flow,
                &infer.call_arg_bindings,
                &infer.expr_types,
                &infer.binding_types,
                &infer.dead_stmts,
                &infer.uncompiled_stmts,
                &infer.open_result_calls,
                None,
            )
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-body inference slices passed directly without a wrapper struct"
)]
fn non_indexable_accesses_for_body(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    flow: &BodyFlow,
    bindings: &[CallArgBinding],
    expr_types: &FxHashMap<ExprId, TypeId>,
    binding_types: &FxHashMap<BindingId, TypeId>,
    dead_stmts: &[StmtId],
    uncompiled_stmts: &[StmtId],
    open_result_calls: &[ExprId],
    routed_infer: Option<&InferOwnerResult>,
) -> Vec<NonIndexableAccess> {
    let body = flow.body();
    let dead_set: FxHashSet<StmtId> =
        dead_stmts.iter().chain(uncompiled_stmts.iter()).copied().collect();
    let dead_idx_set: FxHashSet<StmtIdx> = dead_stmts.iter().map(|s| s.to_idx()).collect();
    let paired_base = routed_infer.and_then(|inf| inf.paired_base());
    let module_vars =
        module_variable_names(db, file_id, paired_base, body, &dead_idx_set).call_mutable;
    let narrowing_enabled = db.type_narrowing_enabled();
    let shadowed_guards = if narrowing_enabled {
        crate::narrow::shadowed_guard_callees_with_base(db, file_id, owner, body, paired_base)
    } else {
        FxHashSet::default()
    };
    let narrow_arc = if narrowing_enabled {
        match routed_infer {
            Some(infer) => crate::narrow::narrow_from_infer(db, file_id, owner, infer, flow, None),
            None => db.narrow(file_id, owner),
        }
    } else {
        None
    };
    let narrow = narrow_arc.as_deref();
    let mut values = DocumentedValues::new(db, flow, bindings, binding_types);
    let mut memo: FxHashMap<ExprId, Option<TypeId>> = FxHashMap::default();
    let mut visiting: FxHashSet<ExprId> = FxHashSet::default();
    let expected_str = db.string(None, false);
    let mut out = Vec::new();

    for (expr_id, expr) in body.exprs_iter() {
        let Expr::Index { base, index } = expr else {
            continue;
        };
        let base_id = ExprId::from_idx(*base);
        let index_id = ExprId::from_idx(*index);
        if body.is_recovered(expr_id)
            || body.is_recovered(base_id)
            || matches!(body.expr(base_id), Expr::Missing)
            || matches!(body.expr(index_id), Expr::Missing)
        {
            continue;
        }
        if !dead_set.is_empty() {
            let enclosing = values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
            if enclosing
                .get(expr_id.into_raw().into_u32() as usize)
                .copied()
                .flatten()
                .is_some_and(|s| dead_set.contains(&s))
            {
                continue;
            }
        }
        if narrow.is_some_and(|sol| sol.expr_index().is_unreachable(sol, expr_id.to_idx())) {
            continue;
        }

        visiting.clear();
        let Some(receiver_ty) = proven_expr_type(
            db,
            flow,
            base_id,
            expr_types,
            narrow,
            &mut values,
            &shadowed_guards,
            &module_vars,
            true,
            &mut memo,
            &mut visiting,
        ) else {
            continue;
        };
        if !is_proven_non_indexable(db, receiver_ty, false) {
            continue;
        }

        visiting.clear();
        let index_may_be_string = proven_expr_type(
            db,
            flow,
            index_id,
            expr_types,
            narrow,
            &mut values,
            &shadowed_guards,
            &module_vars,
            true,
            &mut memo,
            &mut visiting,
        )
        .is_none_or(|idx_ty| {
            crate::subtype::type_sets_overlap(db, expected_str, idx_ty) || {
                if open_result_calls.is_empty() {
                    false
                } else {
                    let enclosing =
                        values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
                    let defs = values.exec_defs().map(|d| d.as_ref());
                    value_may_hold_open_result_with_index(
                        body,
                        open_result_calls,
                        enclosing,
                        defs,
                        values.stmt_reads(),
                        index_id,
                    )
                }
            }
        });
        if !is_proven_non_indexable(db, receiver_ty, index_may_be_string) {
            continue;
        }
        if !open_result_calls.is_empty() {
            let enclosing = values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
            let defs = values.exec_defs().map(|d| d.as_ref());
            if value_may_hold_open_result_with_index(
                body,
                open_result_calls,
                enclosing,
                defs,
                values.stmt_reads(),
                base_id,
            ) {
                continue;
            }
        }

        out.push(NonIndexableAccess { expr: expr_id, receiver_ty });
    }
    out
}
