//! Searches of a metadata object's manager: by a value written in the code,
//! `Справочники.Валюты.НайтиПоКоду("840")`, and repeated in a loop.
//!
//! The spelling is syntax, but whether the receiver searches the database at all is its type's
//! to say: a structure or a common module may have a method of the same name.

use bsl_metadata::MdoType;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal};
use hir_def::resolver::Resolver;
use hir_def::{ExprId, IdConversion, Name};

use super::{HirDatabase, ImplicitDatabaseReadKind, InferenceContext, InferenceDiagnostic};
use crate::method_lookup::is_platform_name;
use crate::method_resolution::{resolve_user_call, UserCallTarget};
use crate::object_resolver::DbObjectResolver;
use crate::platform_type_name::{name_eq_ci, MANAGER_NAMES};

const SEARCHES: [(&str, &str); 3] = [
    ("НайтиПоНаименованию", "FindByDescription"),
    ("НайтиПоКоду", "FindByCode"),
    ("НайтиПоНомеру", "FindByNumber"),
];

impl InferenceContext<'_> {
    /// The object may be missing from the configuration, or named by an expression, and then
    /// the receiver has no type of its own: the collection it is taken from decides.
    ///
    /// Called after `resolve_user_call`, so a user method in `ManagerModule.bsl` has already
    /// answered the call and an unread manager module is marked in `calls_with_unread_target`.
    pub(super) fn report_search_by_literal(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        receiver: ExprId,
        receiver_ty: TypeId,
        method: &Name,
        args: &[ExprId],
    ) {
        if self.calls_with_unread_target.contains(&callee)
            || !is_search_by_literal(&self.body, method, args)
        {
            return;
        }
        // shortcut: uses the sequential receiver type from `infer_expr`, inheriting
        // `infer_if_stmt`'s text-order branch replay; upgrade when `infer` adopts CFG
        // fixed-point typing.
        let resolver = self.get_resolver();
        // Top-level `ObjectManager`/`ThisManager` already passed `resolve_user_call` in
        // `infer_call` (user methods returned early; unread modules are in `calls_with_unread_target`).
        let is_manager = may_be_search_manager(self.db, &resolver, receiver_ty, method, false);
        let taken_from_collection = !is_manager && self.is_unknown(receiver_ty) && {
            let obj_resolver = DbObjectResolver::new(self.db, self.context_file_id);
            match self.body.expr(receiver) {
                Expr::Field { base, field } => {
                    self.expr_types.get(&ExprId::from_idx(*base)).copied().is_some_and(|base_ty| {
                        collection_member_is_search(
                            self.db,
                            &resolver,
                            &obj_resolver,
                            base_ty,
                            Some(field),
                            method,
                        )
                    })
                }
                Expr::Index { base, index } => {
                    let literal_name = match self.body.expr(ExprId::from_idx(*index)) {
                        Expr::Literal(Literal::String(name)) => Some(Name::new(name)),
                        _ => None,
                    };
                    self.expr_types.get(&ExprId::from_idx(*base)).copied().is_some_and(|base_ty| {
                        collection_member_is_search(
                            self.db,
                            &resolver,
                            &obj_resolver,
                            base_ty,
                            literal_name.as_ref(),
                            method,
                        )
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
    mdo.manager_type_prefix().is_some_and(|prefix| {
        !bsl_platform::find_prefixed_methods(prefix, method.as_str()).is_empty()
    })
}

/// Whether a value of type `ty` can be a metadata manager whose platform search `method` runs.
/// One such arm of a union is enough: the search runs on the path that brings it.
fn may_be_search_manager(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    ty: TypeId,
    method: &Name,
    check_user_call: bool,
) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ObjectManager(facet) => {
            mdo_supports_search(facet.mdo, method)
                && (!check_user_call
                    || matches!(
                        resolve_user_call(db, ty, method, resolver),
                        UserCallTarget::NotUserMethod
                    ))
        }
        TypeKind::ThisManager { owner, .. } => {
            mdo_supports_search(owner.mdo_type, method)
                && (!check_user_call
                    || matches!(
                        resolve_user_call(db, ty, method, resolver),
                        UserCallTarget::NotUserMethod
                    ))
        }
        TypeKind::PlatformObject(facet) => MANAGER_NAMES
            .iter()
            .find(|(_, ru, en)| name_eq_ci(&facet.name, ru, en))
            .is_some_and(|(mdo, _, _)| mdo_supports_search(*mdo, method)),
        TypeKind::Union(arms) => {
            arms.iter().any(|arm| may_be_search_manager(db, resolver, *arm, method, true))
        }
        _ => false,
    }
}

fn collection_member_is_search(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    obj_resolver: &DbObjectResolver<'_, dyn HirDatabase>,
    base_ty: TypeId,
    member_name: Option<&Name>,
    method: &Name,
) -> bool {
    match db.lookup_type(base_ty) {
        TypeKind::ManagerCollection(mdo) => {
            if let Some(obj_name) = member_name {
                if let Some(info) =
                    crate::manager_lookup::lookup_manager_field(db, obj_resolver, base_ty, obj_name)
                {
                    return may_be_search_manager(db, resolver, info.ty, method, true);
                }
            }
            mdo_supports_search(*mdo, method)
        }
        TypeKind::Union(arms) => {
            if let Some(obj_name) = member_name {
                let mut resolved = false;
                for &arm in arms.iter() {
                    if matches!(db.lookup_type(arm), TypeKind::ManagerCollection(_)) {
                        if let Some(info) = crate::manager_lookup::lookup_manager_field(
                            db,
                            obj_resolver,
                            arm,
                            obj_name,
                        ) {
                            resolved = true;
                            if may_be_search_manager(db, resolver, info.ty, method, true) {
                                return true;
                            }
                        }
                    }
                }
                if resolved {
                    return false;
                }
            }
            arms.iter().any(|arm| {
                collection_member_is_search(db, resolver, obj_resolver, *arm, member_name, method)
            })
        }
        _ => false,
    }
}
