use std::sync::Arc;

use super::{
    is_self_name, EnvMemberKind, InferenceContext, InferenceDiagnostic, UnresolvedMethodKind,
};
use crate::field_enum::FieldInfo;
use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use hir_def::execution_env::EnvFlags;
use hir_def::hir::Expr;
use hir_def::{ExprId, Name};
use stdx::case::CaseExt;

impl InferenceContext<'_> {
    /// The receiver is the form module's own self reference, written literally.
    ///
    /// The test is on the spelling, not on the inferred type: a parameter or
    /// variable that merely holds a `ФормаКлиентскогоПриложения` came from
    /// somewhere else, and resolving it against THIS module's methods would
    /// invent members it does not have.
    pub(super) fn form_self_receiver_name(&mut self, base_id: ExprId) -> Option<Name> {
        if self.in_dead_branch {
            return None;
        }
        let Expr::Path(name) = self.body.expr(base_id) else { return None };
        let name = name.clone();
        if !is_self_name(&name.as_str().fold_lower()) {
            return None;
        }
        let resolver = self.get_resolver();
        let body_binding_shadows = self.body_binding_applies_at(&name, base_id);
        let body_assignment_shadows =
            !body_binding_shadows && self.body_local_assignment_applies_at(&name, base_id);
        if self.self_name_is_shadowed(
            &name,
            &resolver,
            body_binding_shadows || body_assignment_shadows,
        ) {
            return None;
        }
        let metadata = self.db.module_metadata(resolver.module_id()?);
        (metadata.module_type == bsl_metadata::ModuleType::FormModule && metadata.form.is_some())
            .then_some(name)
    }

    /// A field only the module's own form gives a meaning to: an item of `Элементы`, or a
    /// property the main attribute's extension adds to `ЭтотОбъект`.
    pub(super) fn form_member_field(
        &mut self,
        base: ExprId,
        base_ty: TypeId,
        field: &Name,
    ) -> Option<FieldInfo> {
        let resolver = self.get_resolver();
        if let Some(item) =
            crate::form_items::lookup_form_item_field(self.db, &resolver, base_ty, field)
        {
            return Some(item);
        }
        self.form_self_receiver_name(base)?;
        crate::form_self::form_extension_property(self.db, &resolver, field)
    }

    /// `ЭтотОбъект.Метод()` inside a client common module: select among sibling declarations
    /// reachable in the caller's preprocessor environment, requiring `Экспорт` in every checked
    /// caller environment. Arguments have already been inferred by `infer_call`.
    pub(super) fn infer_self_common_module_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> TypeId {
        let reachable = self.find_reachable_local_methods(method_name);
        if reachable.is_empty() {
            // An adopted extension common module may call an export declared only in the base
            // body, which ordinary (non-weaving) inference resolves via the qualified path so
            // argument-binding diagnostics still see the base signature.
            if self.find_local_method(method_name).is_none() {
                return self.infer_qualified_call(
                    module_name,
                    method_name,
                    args,
                    callee,
                    true,
                    false,
                );
            }
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: callee,
                receiver_name: module_name.clone(),
                method_name: method_name.clone(),
                kind: UnresolvedMethodKind::MethodNotFound,
            });
            return self.db.unknown();
        }
        let exports: Vec<_> = reachable.iter().filter(|m| m.is_export).cloned().collect();
        let chosen_group = if exports.is_empty() {
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: callee,
                receiver_name: module_name.clone(),
                method_name: method_name.clone(),
                kind: UnresolvedMethodKind::MethodNotExport,
            });
            reachable
        } else {
            if !self.body_env.is_empty() {
                let opts = self.db.env_options_for_file(self.context_file_id);
                let decl_env = |m: &hir_def::module_interface::MethodDecl| {
                    if m.id.module.file_id == self.context_file_id {
                        crate::method_environment::effective_method_env(self.db, m.id, &opts)
                    } else {
                        EnvFlags::ALL
                    }
                };
                let mut exports_env = EnvFlags::EMPTY;
                let mut unknown_export_env = false;
                for m in &exports {
                    let env = decl_env(m);
                    if env.is_empty() {
                        unknown_export_env = true;
                        break;
                    }
                    exports_env = exports_env | env;
                }
                if !unknown_export_env && !exports_env.is_empty() {
                    let uncovered = self.body_env.without(exports_env) & self.checked_env;
                    if !uncovered.is_empty() {
                        let non_exports_env = reachable
                            .iter()
                            .filter(|m| !m.is_export)
                            .fold(EnvFlags::EMPTY, |acc, m| acc | decl_env(m));
                        if uncovered.intersects(non_exports_env) {
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::UnresolvedMethodCall {
                                    expr: callee,
                                    receiver_name: module_name.clone(),
                                    method_name: method_name.clone(),
                                    kind: UnresolvedMethodKind::MethodNotExport,
                                },
                            );
                        } else {
                            self.check_member_env(
                                callee,
                                method_name,
                                exports_env,
                                EnvMemberKind::Method,
                            );
                        }
                    }
                }
            }
            exports
        };
        let chosen = chosen_group[0].clone();
        self.finish_local_method_call(chosen, &chosen_group, args, callee, false)
    }

    pub(super) fn finish_local_method_call(
        &mut self,
        method: Arc<hir_def::module_interface::MethodDecl>,
        methods: &[Arc<hir_def::module_interface::MethodDecl>],
        args: &[ExprId],
        callee: ExprId,
        check_env: bool,
    ) -> TypeId {
        // Weaving-base fallbacks resolve into another file whose item tree does
        // not match `context_file_id` — the local directive check only makes
        // sense for true siblings.
        if check_env && method.id.module.file_id == self.context_file_id {
            let method_name = method.name.clone();
            let local_ids: Vec<hir_def::MethodKey> = if methods.is_empty() {
                vec![method.id.local_id]
            } else {
                methods
                    .iter()
                    .filter(|m| m.id.module.file_id == self.context_file_id)
                    .map(|m| m.id.local_id)
                    .collect()
            };
            self.check_local_callee_envs(callee, &method_name, &local_ids);
        }
        // In effective (`&ИзменениеИКонтроль`) inference, prefer the CHANGED
        // body's return over the base-keyed query, so inserted code that consumes
        // a changed sibling's result types correctly.
        let effective_ret = self.effective_local_return(method.id);
        let target_ids = if methods.is_empty() {
            vec![method.id]
        } else {
            methods.iter().map(|m| m.id).collect()
        };
        self.user_call_targets.insert(callee, target_ids);
        let sig =
            crate::method_resolution::materialise_signature_enriched(self.db, method.id, &method);
        let return_ty = effective_ret.unwrap_or_else(|| self.documented_return(method.id, sig.ret));
        let Ok(candidates) =
            crate::user_call_candidates::for_resolved_method(self.db, method.id, return_ty)
        else {
            return self.db.unknown();
        };
        self.record_candidate_call_arg_binding(callee, args, candidates)
    }
}
