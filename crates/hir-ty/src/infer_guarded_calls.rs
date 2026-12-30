//! Calls the security review lists: which of them a name stands for depends on who owns it.

use bsl_platform::security::Category as SecurityCategory;
use bsl_types::kind::TypeKind;
use hir_def::{ExprId, Name};

use super::{HirDatabase, InferenceContext, InferenceDiagnostic, PathWalk, TypeId};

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
        let mut categories = Vec::new();
        collect_guarded_categories_in_type(self.db, receiver_ty, method.as_str(), &mut categories);
        if categories.is_empty() {
            return;
        }
        // shortcut: uses `types_on_every_path` to filter non-reaching local writes when
        // executable flow proves the receiver's types, falling back to `infer_expr`'s
        // sequential receiver type when a reaching definition is opaque or exceeds `PathWalk`'s
        // depth bound; upgrade when `infer` adopts CFG fixed-point typing.
        if self.read_through_local(receiver_expr) {
            if let Some(own_defs) = self.executable_reaching_defs() {
                let mut walk = PathWalk {
                    inferred_leaves: true,
                    own_defs: Some(own_defs),
                    ..PathWalk::default()
                };
                if let Some(path_types) = self.types_on_every_path(receiver_expr, &mut walk) {
                    categories.clear();
                    for ty in path_types {
                        collect_guarded_categories_in_type(
                            self.db,
                            ty,
                            method.as_str(),
                            &mut categories,
                        );
                    }
                }
            }
        }
        for category in categories {
            self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                expr: callee,
                category,
            });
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
