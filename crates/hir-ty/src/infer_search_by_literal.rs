//! Searches of a metadata object's manager: by a value written in the code,
//! `Справочники.Валюты.НайтиПоКоду("840")`, and repeated in a loop.
//!
//! The spelling is syntax, but whether the receiver searches the database at all is its type's
//! to say: a structure or a common module may have a method of the same name.

use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal};
use hir_def::{ExprId, IdConversion, Name};

use super::{ImplicitDatabaseReadKind, InferenceContext, InferenceDiagnostic};
use crate::method_lookup::is_platform_name;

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
        let taken_from_collection = match self.body.expr(receiver) {
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                self.expr_types.get(&ExprId::from_idx(*base)).is_some_and(|ty| {
                    matches!(self.db.lookup_type(*ty), TypeKind::ManagerCollection(_))
                })
            }
            _ => false,
        };
        if taken_from_collection || may_be_object_manager(self.db, receiver_ty) {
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

/// Whether a value of type `ty` can be the manager of a metadata object. One such arm of a union
/// is enough: the search runs on the path that brings it.
fn may_be_object_manager(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ObjectManager(_) | TypeKind::ThisManager { .. } => true,
        TypeKind::Union(arms) => arms.iter().any(|arm| may_be_object_manager(db, *arm)),
        _ => false,
    }
}
