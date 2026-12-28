//! Searches of a metadata object's manager: by a value written in the code,
//! `Справочники.Валюты.НайтиПоКоду("840")`, and repeated in a loop.
//!
//! The spelling is syntax, but whether the receiver searches the database at all is its type's
//! to say: a structure or a common module may have a method of the same name.

use bsl_metadata::MdoType;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal};
use hir_def::resolver::Resolver;
use hir_def::{ExprId, IdConversion, Name};

use super::{
    BareNameUse, HirDatabase, ImplicitDatabaseReadKind, InferenceContext, InferenceDiagnostic,
};
use crate::method_lookup::is_platform_name;
use crate::method_resolution::{resolve_user_call, UserCallTarget};
use crate::platform_type_name::{name_eq_ci, MANAGER_NAMES};

const SEARCHES: [(&str, &str); 3] = [
    ("НайтиПоНаименованию", "FindByDescription"),
    ("НайтиПоКоду", "FindByCode"),
    ("НайтиПоНомеру", "FindByNumber"),
];

impl InferenceContext<'_> {
    /// The object may be missing from the configuration, or named by an expression, and then
    /// the receiver has no type of its own: the collection it is taken from decides.
    pub(super) fn report_search_by_literal(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        receiver: ExprId,
        receiver_ty: TypeId,
        method: &Name,
        args: &[ExprId],
    ) {
        if !is_search_by_literal(&self.body, method, args) {
            return;
        }
        let candidates = self.search_receiver_types(receiver, receiver_ty);
        let resolver = self.get_resolver();
        let is_manager =
            candidates.iter().any(|ty| may_be_search_manager(self.db, &resolver, *ty, method));
        let taken_from_collection =
            !is_manager && candidates.iter().any(|ty| self.is_unknown(*ty)) && {
                match self.body.expr(receiver) {
                    Expr::Field { base, .. } | Expr::Index { base, .. } => {
                        let base_id = ExprId::from_idx(*base);
                        self.expr_types.get(&base_id).copied().is_some_and(|base_ty| {
                            self.search_receiver_types(base_id, base_ty)
                                .into_iter()
                                .any(|ty| may_be_search_collection(self.db, ty, method))
                        })
                    }
                    _ => false,
                }
            };
        if is_manager || taken_from_collection {
            self.push_inference_diagnostic(InferenceDiagnostic::SearchByLiteral {
                expr: call_expr,
                callee,
                method: method.clone(),
            });
        }
    }

    /// A local's sequential type keeps only the textually last write, so a dead branch or a
    /// sibling branch can hide a manager or collection that actually reaches this call.
    fn search_receiver_types(&mut self, expr: ExprId, fallback_ty: TypeId) -> Vec<TypeId> {
        if self.checked_receivers.contains_key(&expr) {
            return vec![fallback_ty];
        }
        let Expr::Path(name) = self.body.expr(expr).clone() else {
            return vec![fallback_ty];
        };
        if !self.body_owns_bare_name_at(&name, expr, BareNameUse::ReadValue).assigned_in_body {
            return vec![fallback_ty];
        }
        let Some(stmt) = self.enclosing_stmt_of(expr) else {
            return vec![fallback_ty];
        };
        let Some(defs) = self.executable_reaching_defs() else {
            return vec![fallback_ty];
        };
        let Some(raw_defs) = defs.defs_for_var_at_stmt(name.as_str(), stmt) else {
            return vec![fallback_ty];
        };
        if raw_defs.is_empty() {
            return vec![fallback_ty];
        }
        let read_scope = self.compile_scope_at_expr(expr);
        self.reaching_defs_of(raw_defs)
            .into_iter()
            .filter(|def| {
                if let Some(def_stmt) = def.stmt {
                    let Some(scope) = self.body_stmt_scopes.get(&def_stmt).copied() else {
                        return false;
                    };
                    if !scope.may_overlap(read_scope) {
                        return false;
                    }
                }
                if let Some(binding) = def.binding {
                    match self.body_binding_scope_stmts.get(&binding) {
                        Some(def_stmt) => {
                            let Some(scope) = self.body_stmt_scopes.get(def_stmt).copied() else {
                                return false;
                            };
                            if !scope.may_overlap(read_scope) {
                                return false;
                            }
                        }
                        None if self.body.params().any(|param| param == binding) => {}
                        None => return false,
                    }
                }
                true
            })
            .filter_map(|def| (!def.possible_write).then_some(def.ty).flatten())
            .collect()
    }

    /// A manager's platform search inside a loop reads the database on every pass. A user method
    /// of the same name is not one, so the call must have resolved to the platform.
    pub(super) fn report_search_in_loop(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        receiver_ty: TypeId,
        method: &Name,
    ) {
        if self.loop_depth > 0
            && !self.calls_with_unread_target.contains(&callee)
            && matches!(self.db.lookup_type(receiver_ty), TypeKind::ObjectManager(_))
            && (is_search(method)
                || is_platform_name(method, "НайтиПоРеквизиту", "FindByAttribute"))
            && self.platform_read_call_is_resolved(callee, false)
        {
            self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                expr: call_expr,
                kind: ImplicitDatabaseReadKind::ManagerFind { method: method.clone() },
            });
        }
    }
}

fn is_search(method: &Name) -> bool {
    SEARCHES.iter().any(|(ru, en)| is_platform_name(method, ru, en))
}

/// Whether the call is spelled as a search by a string or number literal, or by nothing at all.
fn is_search_by_literal(body: &Body, method: &Name, args: &[ExprId]) -> bool {
    is_search(method)
        && args.first().is_none_or(|arg| {
            matches!(body.expr(*arg), Expr::Literal(Literal::String(_) | Literal::Number(_)))
        })
}

fn mdo_supports_search(mdo: MdoType, method: &Name) -> bool {
    let Some(prefix) = mdo.manager_type_prefix() else {
        return false;
    };
    if bsl_platform::PlatformData::instance().all_methods().is_empty() {
        return true;
    }
    !bsl_platform::find_prefixed_methods(prefix, method.as_str()).is_empty()
}

/// Whether a value of type `ty` can be a metadata manager whose platform search `method` runs.
/// One such arm of a union is enough: the search runs on the path that brings it.
fn may_be_search_manager(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    ty: TypeId,
    method: &Name,
) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ObjectManager(facet) => {
            mdo_supports_search(facet.mdo, method)
                && matches!(
                    resolve_user_call(db, ty, method, resolver),
                    UserCallTarget::NotUserMethod
                )
        }
        TypeKind::ThisManager { owner, .. } => {
            mdo_supports_search(owner.mdo_type, method)
                && matches!(
                    resolve_user_call(db, ty, method, resolver),
                    UserCallTarget::NotUserMethod
                )
        }
        TypeKind::PlatformObject(facet) => MANAGER_NAMES
            .iter()
            .find(|(_, ru, en)| name_eq_ci(&facet.name, ru, en))
            .is_some_and(|(mdo, _, _)| mdo_supports_search(*mdo, method)),
        TypeKind::Union(arms) => {
            arms.iter().any(|arm| may_be_search_manager(db, resolver, *arm, method))
        }
        _ => false,
    }
}

fn may_be_search_collection(db: &dyn TypeKernelDb, ty: TypeId, method: &Name) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ManagerCollection(mdo) => mdo_supports_search(*mdo, method),
        TypeKind::Union(arms) => arms.iter().any(|arm| may_be_search_collection(db, *arm, method)),
        _ => false,
    }
}
