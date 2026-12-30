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
        // shortcut: starts from `infer_expr`'s sequential receiver type (inheriting
        // `infer_if_stmt`'s text-order branch replay and `Expr::Ternary` typing) and uses
        // `types_on_every_path` only to suppress a local receiver whose reaching assignments
        // prove the guarded type cannot reach this read; upgrade when `infer` adopts CFG
        // fixed-point typing.
        let Some(category) = guarded_type_category_for_ty(self.db, receiver_ty, method.as_str())
        else {
            return;
        };
        if self.read_through_local(receiver_expr) {
            if let Some(own_defs) = self.executable_reaching_defs() {
                let mut walk = PathWalk {
                    inferred_leaves: true,
                    own_defs: Some(own_defs),
                    ..PathWalk::default()
                };
                match self.types_on_every_path(receiver_expr, &mut walk) {
                    Some(path_types)
                        if !path_types.iter().any(|&ty| {
                            guarded_type_category_for_ty(self.db, ty, method.as_str())
                                == Some(category)
                        }) =>
                    {
                        return;
                    }
                    None if walk.no_flow_state => return,
                    _ => {}
                }
            }
        }
        self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall { expr: callee, category });
    }
}

fn guarded_type_category_for_ty(
    db: &dyn HirDatabase,
    ty: TypeId,
    method: &str,
) -> Option<SecurityCategory> {
    match db.lookup_type(ty) {
        TypeKind::PlatformObject(facet) => guarded_type_call(&facet.name, method),
        TypeKind::Union(arms) => {
            // Mirrors `method_lookup::union`: ignore `Undefined`/`Null` arms and report
            // when every remaining live arm resolves to the same guarded category.
            let mut category = None;
            for &arm in arms.iter() {
                if matches!(db.lookup_type(arm), TypeKind::Undefined | TypeKind::Null) {
                    continue;
                }
                let arm_cat = guarded_type_category_for_ty(db, arm, method)?;
                match category {
                    None => category = Some(arm_cat),
                    Some(prev) if prev == arm_cat => {}
                    Some(_) => return None,
                }
            }
            category
        }
        _ => None,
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
