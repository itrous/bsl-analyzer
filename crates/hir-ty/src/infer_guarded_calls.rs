//! Calls the security review lists: which of them a name stands for depends on who owns it.

use std::sync::Arc;

use bsl_platform::security::Category as SecurityCategory;
use bsl_types::kind::TypeKind;
use cfg_types::IdConversion;
use dataflow::reaching_defs::{DefSite, ReachingDefsResult};
use hir_def::body::events::EvalPoint;
use hir_def::{Expr, ExprId, Name, Stmt, StmtId};

use super::{HirDatabase, InferenceContext, InferenceDiagnostic, TypeId};

impl InferenceContext<'_> {
    pub(super) fn report_guarded_type_call(
        &mut self,
        callee: ExprId,
        receiver_expr: ExprId,
        receiver_ty: TypeId,
        method: &Name,
    ) {
        if !bsl_platform::security::registry().has_type_method(method.as_str()) {
            return;
        }
        let mut reachable = Vec::new();
        let mut active = Vec::new();
        let mut defs = None;
        self.collect_guarded_receiver_types(
            receiver_expr,
            Some(receiver_ty),
            &mut defs,
            &mut active,
            &mut reachable,
        );
        let mut categories = Vec::new();
        for ty in reachable {
            collect_guarded_categories_in_type(self.db, ty, method.as_str(), &mut categories);
        }
        for category in categories {
            self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                expr: callee,
                category,
            });
        }
    }

    /// Collects the types `expr` can hold on executable paths reaching it, so an assignment
    /// trapped in a branch that exits early (`Возврат` / `ВызватьИсключение`) cannot leak
    /// into a later call on the same local, while conditional assignments, ternaries and
    /// unions stay seen.
    fn collect_guarded_receiver_types(
        &self,
        expr: ExprId,
        fallback_ty: Option<TypeId>,
        defs: &mut Option<Option<Arc<ReachingDefsResult>>>,
        active: &mut Vec<ExprId>,
        out: &mut Vec<TypeId>,
    ) {
        const MAX_DEPTH: usize = 16;
        if active.contains(&expr) || active.len() >= MAX_DEPTH {
            return;
        }
        if let Some(&checked) = self.checked_receivers.get(&expr) {
            if !out.contains(&checked) {
                out.push(checked);
            }
            return;
        }
        let push_ty = |ty: TypeId, out: &mut Vec<TypeId>| {
            if !out.contains(&ty) {
                out.push(ty);
            }
        };
        let push_expr_ty = |out: &mut Vec<TypeId>| {
            if let Some(ty) = fallback_ty.or_else(|| self.expr_types.get(&expr).copied()) {
                push_ty(ty, out);
            }
        };
        let through_receiver = |base_expr: ExprId,
                                defs: &mut Option<Option<Arc<ReachingDefsResult>>>,
                                active: &mut Vec<ExprId>,
                                out: &mut Vec<TypeId>| {
            let Some(&walked) = self.expr_types.get(&base_expr) else { return };
            let mut base_types = Vec::new();
            self.collect_guarded_receiver_types(base_expr, None, defs, active, &mut base_types);
            if base_types.contains(&walked) {
                push_expr_ty(out);
            }
        };
        match self.body.expr(expr) {
            Expr::Ternary { then_expr, else_expr, .. } => {
                active.push(expr);
                self.collect_guarded_receiver_types(
                    ExprId::from_idx(*then_expr),
                    None,
                    defs,
                    active,
                    out,
                );
                self.collect_guarded_receiver_types(
                    ExprId::from_idx(*else_expr),
                    None,
                    defs,
                    active,
                    out,
                );
                active.pop();
            }
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                active.push(expr);
                through_receiver(ExprId::from_idx(*base), defs, active, out);
                active.pop();
            }
            Expr::MethodCall { receiver, .. } => {
                active.push(expr);
                through_receiver(ExprId::from_idx(*receiver), defs, active, out);
                active.pop();
            }
            Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                Expr::Field { base, .. } => {
                    active.push(expr);
                    through_receiver(ExprId::from_idx(*base), defs, active, out);
                    active.pop();
                }
                _ => push_expr_ty(out),
            },
            Expr::Path(name) if self.body_writes_name(name) => {
                let Some(use_stmt) = self.enclosing_stmt_of(expr) else {
                    push_expr_ty(out);
                    return;
                };
                let defs_arc = defs.get_or_insert_with(|| self.executable_reaching_defs()).clone();
                let Some(defs_arc) = defs_arc else {
                    push_expr_ty(out);
                    return;
                };
                let point = defs_arc.events().point_of(expr).unwrap_or(EvalPoint::Stmt(use_stmt));
                let found = match point {
                    EvalPoint::Header(header) => {
                        defs_arc.defs_for_var_at_header(name.as_str(), header)
                    }
                    EvalPoint::Stmt(_) => defs_arc.defs_for_var_at_stmt(name.as_str(), use_stmt),
                };
                let Some(found) = found else { return };
                active.push(expr);
                for def in found {
                    match def.def_site {
                        DefSite::Assignment(stmt_raw) => {
                            let stmt = StmtId::from_raw(stmt_raw);
                            if let Stmt::Assign { target, value } = self.body.stmt(stmt) {
                                if matches!(self.body.expr_idx(*target), Expr::Path(_)) {
                                    self.collect_guarded_receiver_types(
                                        ExprId::from_idx(*value),
                                        None,
                                        defs,
                                        active,
                                        out,
                                    );
                                }
                            }
                        }
                        DefSite::ForEachLoop(binding) => {
                            if let Some(loop_stmt) = self.loop_stmt_of_binding(binding) {
                                if let Stmt::ForEach { collection, .. } = self.body.stmt(loop_stmt)
                                {
                                    let mut collection_types = Vec::new();
                                    self.collect_guarded_receiver_types(
                                        ExprId::from_idx(*collection),
                                        None,
                                        defs,
                                        active,
                                        &mut collection_types,
                                    );
                                    for collection_ty in collection_types {
                                        if let Some(elem_ty) =
                                            crate::iteration_lookup::resolve_iter_element_ty(
                                                self.db,
                                                collection_ty,
                                            )
                                        {
                                            push_ty(elem_ty, out);
                                        }
                                    }
                                    continue;
                                }
                            }
                            if let Some(&ty) = self.binding_types.get(&binding) {
                                push_ty(ty, out);
                            }
                        }
                        DefSite::Parameter(binding)
                        | DefSite::VarDecl(binding)
                        | DefSite::ForLoop(binding) => {
                            if let Some(&ty) = self.binding_types.get(&binding) {
                                push_ty(ty, out);
                            }
                        }
                        DefSite::Unknown | DefSite::MayWrite(_) => {}
                    }
                }
                active.pop();
            }
            _ => push_expr_ty(out),
        }
    }
}

fn collect_guarded_categories_in_type(
    db: &dyn HirDatabase,
    ty: TypeId,
    method: &str,
    out: &mut Vec<SecurityCategory>,
) {
    match db.lookup_type(ty) {
        TypeKind::PlatformObject(facet) => {
            if let Some(category) = guarded_type_call(&facet.name, method) {
                if !out.contains(&category) {
                    out.push(category);
                }
            }
        }
        TypeKind::Union(arms) => {
            for &arm in arms.iter() {
                collect_guarded_categories_in_type(db, arm, method, out);
            }
        }
        _ => {}
    }
}

/// Categories whose verdict is drawn here rather than in lowering, because it
/// depends on who owns the name. The surfaces keep separate lists: a
/// category is admitted to a surface only together with the projection that
/// reports it and with its own measure on a real configuration, and the lists
/// differ today — the file-system category has been measured on bare calls
/// alone, so a future library method of that category cannot slip onto the
/// qualified path by inheriting one shared list.
const QUALIFIED_GUARDED_CATEGORIES: &[SecurityCategory] = &[SecurityCategory::ExternalApp];
const TYPE_GUARDED_CATEGORIES: &[SecurityCategory] = &[SecurityCategory::FileSystem];
const BARE_GUARDED_CATEGORIES: &[SecurityCategory] =
    &[SecurityCategory::ExternalApp, SecurityCategory::FileSystem];

fn guarded_category(
    entry: &bsl_platform::security::SecurityEntry,
    admitted: &[SecurityCategory],
) -> Option<SecurityCategory> {
    admitted.contains(&entry.category).then_some(entry.category)
}

/// A method of a library common module, matched only under a declared owner.
pub(super) fn guarded_module_call(receiver: &str, method: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry()
        .lookup_module_method(receiver, method)
        .and_then(|entry| guarded_category(entry, QUALIFIED_GUARDED_CATEGORIES))
}

/// A method of a platform type, matched by the type the receiver was inferred to have.
fn guarded_type_call(type_name: &str, method: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry()
        .lookup_type_method(type_name, method)
        .and_then(|entry| guarded_category(entry, TYPE_GUARDED_CATEGORIES))
}

/// A global-context method. Reachable only as a bare call: a qualified one names
/// something else that shares the spelling.
pub(super) fn guarded_global_call(name: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry()
        .lookup_global(name)
        .and_then(|entry| guarded_category(entry, BARE_GUARDED_CATEGORIES))
}
