use dataflow::reaching_defs::DefSite;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt, UnaryOp};
use hir_def::{ExprId, IdConversion, Name, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};

use bsl_types::builders::Builders;
use bsl_types::kind::{TypeId, TypeKind};

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{CallArgBinding, InferenceDiagnostic};
use crate::narrow::NarrowSolution;

use super::DocumentedValues;

pub(super) fn is_platform_type_global_call(binding: &CallArgBinding) -> bool {
    let Some(type_callable) = crate::builtin::builtin_functions().callable_id("Тип") else {
        return false;
    };
    let candidates = binding.candidate.candidates.as_slice();
    !candidates.is_empty()
        && candidates.iter().all(|candidate| {
            matches!(
                candidate.id,
                crate::call_resolution::CandidateId::Builtin { callable, .. }
                    if callable == type_callable
            )
        })
}

fn is_concrete_proven(db: &dyn HirDatabase, ty: TypeId) -> bool {
    !matches!(db.lookup_type(ty), TypeKind::Unknown | TypeKind::Any | TypeKind::Never)
}

#[allow(
    clippy::too_many_arguments,
    reason = "per-call proof context passed directly without a single-use wrapper"
)]
pub(super) fn check_wrong_type_function_usage(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    open_result_calls: &[ExprId],
    binding: &CallArgBinding,
    expr_types: &FxHashMap<ExprId, TypeId>,
    narrow: Option<&NarrowSolution>,
    values: &mut DocumentedValues<'_>,
    shadowed_guards: &FxHashSet<Name>,
    module_vars: &FxHashSet<Name>,
    memo: &mut FxHashMap<ExprId, Option<TypeId>>,
) -> Option<InferenceDiagnostic> {
    let body = flow.body();
    if let Expr::Path(callee_name) = body.expr(binding.call_expr) {
        if crate::narrow::is_guard_callee_shadowed(shadowed_guards, callee_name) {
            return None;
        }
    }

    let arg_id = binding.args[0];
    let mut visiting = FxHashSet::default();
    let actual = proven_expr_type(
        db,
        flow,
        arg_id,
        expr_types,
        narrow,
        values,
        shadowed_guards,
        module_vars,
        false,
        memo,
        &mut visiting,
    )?;

    let expected = db.string(None, false);
    if !is_concrete_proven(db, actual) || crate::subtype::type_sets_overlap(db, expected, actual) {
        return None;
    }

    if !open_result_calls.is_empty() {
        let enclosing = values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
        let defs = values.exec_defs().map(|d| d.as_ref());
        let stmt_reads = values.stmt_reads();
        if crate::infer::value_may_hold_open_result_with_index(
            body,
            open_result_calls,
            enclosing,
            defs,
            stmt_reads,
            arg_id,
        ) {
            return None;
        }
    }

    let is_english = matches!(
        body.expr(binding.call_expr),
        Expr::Path(name) if name.as_str().eq_ignore_ascii_case("type")
    );
    Some(InferenceDiagnostic::WrongTypeFunctionUsage {
        expr: arg_id,
        callee: binding.call_expr,
        expected,
        actual,
        is_english,
    })
}

/// Resolves a flow-proven concrete type (never `Unknown`, `Any`, or `Never`) for an
/// expression. Memoized per body so each expression is evaluated at most once even
/// across multi-branch loops when narrowing is disabled.
///
/// When `reject_shared_vars` is true, module-level `Перем` and application-module
/// exported variables are rejected unconditionally (preserving aliasing safety against
/// by-ref parameters).
#[allow(
    clippy::too_many_arguments,
    reason = "recursive proof parameters passed directly without a wrapper struct"
)]
pub(crate) fn proven_expr_type(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    expr_id: ExprId,
    expr_types: &FxHashMap<ExprId, TypeId>,
    narrow: Option<&NarrowSolution>,
    values: &mut DocumentedValues<'_>,
    shadowed_guards: &FxHashSet<Name>,
    module_vars: &FxHashSet<Name>,
    reject_shared_vars: bool,
    memo: &mut FxHashMap<ExprId, Option<TypeId>>,
    visiting: &mut FxHashSet<ExprId>,
) -> Option<TypeId> {
    if let Some(&cached) = memo.get(&expr_id) {
        return cached;
    }
    if !visiting.insert(expr_id) {
        return None;
    }
    let result = proven_expr_type_inner(
        db,
        flow,
        expr_id,
        expr_types,
        narrow,
        values,
        shadowed_guards,
        module_vars,
        reject_shared_vars,
        memo,
        visiting,
    )
    .filter(|&ty| is_concrete_proven(db, ty));
    visiting.remove(&expr_id);
    memo.insert(expr_id, result);
    result
}

#[allow(
    clippy::too_many_arguments,
    reason = "recursive proof parameters passed directly without a wrapper struct"
)]
fn proven_expr_type_inner(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    expr_id: ExprId,
    expr_types: &FxHashMap<ExprId, TypeId>,
    narrow: Option<&NarrowSolution>,
    values: &mut DocumentedValues<'_>,
    shadowed_guards: &FxHashSet<Name>,
    module_vars: &FxHashSet<Name>,
    reject_shared_vars: bool,
    memo: &mut FxHashMap<ExprId, Option<TypeId>>,
    visiting: &mut FxHashSet<ExprId>,
) -> Option<TypeId> {
    let body = flow.body();
    let base = expr_types.get(&expr_id).copied().unwrap_or_else(|| db.unknown());
    match body.expr(expr_id) {
        // Container elements (`М[0]`) are mutable at runtime (`М[0] = Новый Массив`), so a
        // prior element facet does not prove the indexed value's type on its own.
        Expr::Index { .. } => None,
        Expr::UnaryOp { expr, op } => match op {
            UnaryOp::Not => Some(db.boolean()),
            UnaryOp::Neg | UnaryOp::Plus => {
                let inner = proven_expr_type(
                    db,
                    flow,
                    ExprId::from_idx(*expr),
                    expr_types,
                    narrow,
                    values,
                    shadowed_guards,
                    module_vars,
                    reject_shared_vars,
                    memo,
                    visiting,
                )?;
                crate::infer::eval_unary_op_type(db, *op, inner)
            }
        },
        Expr::BinaryOp { lhs, rhs, op } => match op {
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or => Some(db.boolean()),
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                let l = proven_expr_type(
                    db,
                    flow,
                    ExprId::from_idx(*lhs),
                    expr_types,
                    narrow,
                    values,
                    shadowed_guards,
                    module_vars,
                    reject_shared_vars,
                    memo,
                    visiting,
                )?;
                let r = proven_expr_type(
                    db,
                    flow,
                    ExprId::from_idx(*rhs),
                    expr_types,
                    narrow,
                    values,
                    shadowed_guards,
                    module_vars,
                    reject_shared_vars,
                    memo,
                    visiting,
                )?;
                crate::infer::eval_binary_op_type(db, *op, l, r)
            }
        },
        Expr::Ternary { then_expr, else_expr, .. } => {
            let t = proven_expr_type(
                db,
                flow,
                ExprId::from_idx(*then_expr),
                expr_types,
                narrow,
                values,
                shadowed_guards,
                module_vars,
                reject_shared_vars,
                memo,
                visiting,
            )?;
            let e = proven_expr_type(
                db,
                flow,
                ExprId::from_idx(*else_expr),
                expr_types,
                narrow,
                values,
                shadowed_guards,
                module_vars,
                reject_shared_vars,
                memo,
                visiting,
            )?;
            Some(db.union(vec![t, e]))
        }
        Expr::Call { callee, args } => {
            let callee_id = ExprId::from_idx(*callee);
            if let Expr::Path(name) = body.expr(callee_id) {
                if crate::builtin::returns_first_argument_type(name.as_str())
                    && values.is_builtin_call(callee_id)
                {
                    let &first = args.first()?;
                    return proven_expr_type(
                        db,
                        flow,
                        ExprId::from_idx(first),
                        expr_types,
                        narrow,
                        values,
                        shadowed_guards,
                        module_vars,
                        reject_shared_vars,
                        memo,
                        visiting,
                    );
                }
            }
            Some(base)
        }
        Expr::Path(name) => {
            let is_module_var =
                module_vars.contains(&Name::new(intern::NormName::intern(name.as_str()).as_str()));
            if reject_shared_vars && is_module_var {
                return None;
            }

            if let Some(sol) = narrow {
                let index = sol.expr_index();
                if index.is_unreachable(sol, expr_id.to_idx()) {
                    return None;
                }
                let flow_ty = match index.flow_type_at(db, sol, body, expr_id.to_idx(), name) {
                    Some(ty) if is_concrete_proven(db, ty) => {
                        crate::narrow::prefer_refined_base(db, ty, base)
                    }
                    Some(_) => {
                        // `narrow::transfer_loop_var_bind` resets `Для` counters to `Opaque([])`;
                        // recover numeric `ForLoop` counters without re-entering full RHS walks.
                        if let Some(for_ty) = for_loop_counter_ty(db, body, expr_id, name, values) {
                            for_ty
                        } else {
                            db.unknown()
                        }
                    }
                    None => {
                        if is_module_var || values.is_local_written(name) {
                            return None;
                        }
                        if index.is_expr_rebound_before_read(sol, body, expr_id.to_idx(), name) {
                            db.unknown()
                        } else {
                            base
                        }
                    }
                };
                let mut guard_shadowed = |callee: &Name| {
                    crate::narrow::is_guard_callee_shadowed(shadowed_guards, callee)
                };
                let mut rebound = |var: &Name, within: ExprIdx| {
                    values.rebound_within(
                        expr_id,
                        var,
                        within,
                        module_vars,
                        shadowed_guards,
                        narrow,
                    )
                };
                return Some(index.refine_by_expr_guards(
                    db,
                    body,
                    expr_id.to_idx(),
                    name,
                    flow_ty,
                    db.unknown(),
                    &mut rebound,
                    &mut guard_shadowed,
                ));
            }

            // Narrowing disabled: prove unambiguous local variables from executable reaching
            // definitions (indexed via `StatementReadIndex` and memoized above).
            let enclosing = values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
            let stmt = enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten();
            if let Some(stmt) = stmt {
                if values.rebinding_write_may_reach(expr_id, name.as_str(), stmt) {
                    return None;
                }
            }
            if is_module_var {
                return None;
            }
            let stmt = stmt?;
            let defs = values.exec_defs().cloned()?;
            let reaching = crate::possible_writes::defs_reaching_read_with_index(
                body,
                &defs,
                name.as_str(),
                expr_id,
                stmt,
                values.stmt_reads(),
            )?;
            if reaching.is_empty() {
                return (!values.is_local_written(name)).then_some(base);
            }
            let mut arm_types = Vec::with_capacity(reaching.len());
            for def in reaching {
                match def.def_site {
                    DefSite::Parameter(_) => {
                        if !values.is_local_written(name) {
                            arm_types.push(base);
                        } else {
                            return None;
                        }
                    }
                    DefSite::ForLoop(_) => arm_types.push(db.number(None, None)),
                    DefSite::Assignment(stmt_raw) => match body.stmt(StmtId::from_raw(stmt_raw)) {
                        Stmt::Assign { target, value }
                            if matches!(body.expr_idx(*target), Expr::Path(_)) =>
                        {
                            let rhs_ty = proven_expr_type(
                                db,
                                flow,
                                ExprId::from_idx(*value),
                                expr_types,
                                narrow,
                                values,
                                shadowed_guards,
                                module_vars,
                                reject_shared_vars,
                                memo,
                                visiting,
                            )?;
                            arm_types.push(rhs_ty);
                        }
                        _ => return None,
                    },
                    _ => return None,
                }
            }
            Some(db.union(arm_types))
        }
        _ => Some(base),
    }
}

fn for_loop_counter_ty(
    db: &dyn HirDatabase,
    body: &hir_def::body::Body,
    expr_id: ExprId,
    name: &Name,
    values: &DocumentedValues<'_>,
) -> Option<TypeId> {
    if values.is_hir_suppressed() || !values.is_for_loop_var(name) {
        return None;
    }
    let enclosing = values.enclosing_stmt.get_or_init(|| body.build_enclosing_stmt_index());
    let stmt = enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten()?;
    let defs = values.exec_defs()?;
    let reaching = crate::possible_writes::defs_reaching_read_with_index(
        body,
        defs,
        name.as_str(),
        expr_id,
        stmt,
        values.stmt_reads(),
    )?;
    (!reaching.is_empty() && reaching.iter().all(|d| matches!(d.def_site, DefSite::ForLoop(_))))
        .then(|| db.number(None, None))
}
