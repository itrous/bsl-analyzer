//! A metadata object looked up by a value written in the code, `Справочники.Валюты.НайтиПоКоду("840")`.
//!
//! The spelling is syntax, but whether the receiver searches the database at all is its type's
//! to say: a structure or a common module may have a method of the same name.

use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};
use hir_def::body::Body;
use hir_def::hir::{Expr, Literal};
use hir_def::{ExprId, Name};

use crate::method_lookup::is_platform_name;

const SEARCHES: [(&str, &str); 3] = [
    ("НайтиПоНаименованию", "FindByDescription"),
    ("НайтиПоКоду", "FindByCode"),
    ("НайтиПоНомеру", "FindByNumber"),
];

/// Whether the call is spelled as a search by a string or number literal, or by nothing at all.
pub(crate) fn is_search_by_literal(body: &Body, method: &Name, args: &[ExprId]) -> bool {
    SEARCHES.iter().any(|(ru, en)| is_platform_name(method, ru, en))
        && args.first().is_none_or(|arg| {
            matches!(body.expr(*arg), Expr::Literal(Literal::String(_) | Literal::Number(_)))
        })
}

/// Whether a value of type `ty` can be the manager of a metadata object. One such arm of a union
/// is enough: the search runs on the path that brings it.
pub(crate) fn may_be_object_manager(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::ObjectManager(_) | TypeKind::ThisManager { .. } => true,
        TypeKind::Union(arms) => arms.iter().any(|arm| may_be_object_manager(db, *arm)),
        _ => false,
    }
}
