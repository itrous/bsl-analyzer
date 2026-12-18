use bsl_types::kind::TypeId;
use hir_def::MethodId;

use crate::call_resolution::{CallCandidateSet, CallSignature, DuplicateCandidateId};
use crate::db::HirDatabase;

pub(crate) fn for_resolved_method(
    db: &dyn HirDatabase,
    primary_method: MethodId,
    primary_return: TypeId,
) -> Result<CallCandidateSet, DuplicateCandidateId> {
    for_resolved_methods(db, &[(primary_method, primary_return)])
}

pub(crate) fn for_resolved_methods(
    db: &dyn HirDatabase,
    resolved: &[(MethodId, TypeId)],
) -> Result<CallCandidateSet, DuplicateCandidateId> {
    let mut candidates: Vec<CallSignature> = Vec::with_capacity(resolved.len());
    for &(method_id, return_ty) in resolved {
        let options = db.env_options_for_file(method_id.module.file_id);
        if let Some(method) = db.interface_method(method_id) {
            let signature =
                crate::method_resolution::materialise_signature_enriched(db, method.id, &method);
            let environment =
                crate::method_environment::effective_method_env(db, method.id, &options);
            candidates.push(CallSignature::from_user_method(
                &method,
                &signature,
                return_ty,
                environment,
            ));
        }
    }
    CallCandidateSet::try_from(candidates)
}
