use std::sync::Arc;

use super::{
    is_self_name, BareNameOrigin, EnvMemberKind, InferenceContext, InferenceDiagnostic,
    UnresolvedMethodKind,
};
use crate::field_enum::FieldInfo;
use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use hir_def::execution_env::EnvFlags;
use hir_def::hir::Expr;
use hir_def::resolver::Resolver;
use hir_def::{ExprId, Name};
use stdx::case::CaseExt;

impl InferenceContext<'_> {
    /// Possible execution environments and `(Сервер = true, Сервер = false)` mode masks for
    /// `owner`: module metadata and compilation options come from `file_id`, while method
    /// declarations come from `local_symbols` (the spliced effective interface in `new_effective`)
    /// when present and from `db.interface_method` otherwise.
    pub(super) fn owner_possible_env_modes_for(
        db: &dyn crate::db::HirDatabase,
        file_id: vfs::FileId,
        local_symbols: Option<&hir_def::ModuleInterface>,
        owner: hir_def::DefWithBodyId,
    ) -> (Option<EnvFlags>, EnvFlags, EnvFlags) {
        let opts = db.env_options_for_file(file_id);
        let metadata = db.module_metadata(hir_def::ModuleId::new(file_id));
        let (possible, decl_modes) = match owner {
            hir_def::DefWithBodyId::Method(local_id) => {
                let db_decl;
                let decl = match local_symbols {
                    Some(symbols) => symbols.find_method_by_key(local_id),
                    None => {
                        db_decl = db.interface_method(hir_def::MethodId {
                            module: hir_def::ModuleId::new(file_id),
                            local_id,
                        });
                        db_decl.as_deref()
                    }
                };
                let possible = decl.and_then(|d| {
                    crate::method_environment::possible_declaration_env(
                        db,
                        file_id,
                        &metadata,
                        Some(d),
                        &opts,
                    )
                });
                (possible, decl.map(|d| (d.preproc_server_true, d.preproc_server_false)))
            }
            hir_def::DefWithBodyId::ModuleCode => (
                crate::method_environment::possible_declaration_env(
                    db, file_id, &metadata, None, &opts,
                ),
                None,
            ),
        };
        let base = possible.unwrap_or(EnvFlags::ALL);
        let (mut st, mut sf) = hir_def::execution_env::initial_server_mode_envs(base);
        if let Some((decl_st, decl_sf)) = decl_modes {
            st = st & decl_st;
            sf = sf & decl_sf;
        }
        (possible, st, sf)
    }

    pub(super) fn weaving_keeps_body_env(
        db: &dyn crate::db::HirDatabase,
        ext_file_id: vfs::FileId,
        owner: hir_def::DefWithBodyId,
    ) -> bool {
        let ext_module = hir_def::ModuleId::new(ext_file_id);
        if db.module_metadata(ext_module).module_type != bsl_metadata::ModuleType::CommonModule {
            return false;
        }
        !matches!(
            owner,
            hir_def::DefWithBodyId::Method(local_id)
                if db
                    .interface_method(hir_def::MethodId { module: ext_module, local_id })
                    .is_some_and(|d| {
                        d.directives.iter().any(|k| {
                            matches!(
                                k,
                                hir_def::item_tree::AnnotationKind::Before
                                    | hir_def::item_tree::AnnotationKind::After
                                    | hir_def::item_tree::AnnotationKind::Instead
                            )
                        })
                    })
        )
    }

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

    /// The owner of a name the body writes. A write to an attribute of the form or the module's
    /// own object gives that member a value: it does not make the name a local of the body, so
    /// later reads keep the owner while their type still follows the written value.
    pub(super) fn written_name_origin(
        &self,
        resolver: &Resolver,
        name: &Name,
        shadowed: bool,
    ) -> BareNameOrigin {
        if shadowed {
            return BareNameOrigin::FlowLocal;
        }
        if !self.in_method_without_form_context()
            && (crate::form_attr::is_form_attribute(self.db, resolver, name)
                || crate::form_self::ordinary_form_surface_owns_name(self.db, resolver, name))
        {
            return BareNameOrigin::FormMember;
        }
        if crate::this_object_attr::resolve_this_object_member(self.db, resolver, name).is_some()
            || crate::this_object_attr::resolve_this_record_set_member(self.db, resolver, name)
                .is_some()
        {
            return BareNameOrigin::ObjectMember;
        }
        BareNameOrigin::FlowLocal
    }

    /// `ЭтотОбъект.Метод()` inside a client common module: select among sibling declarations
    /// reachable in the caller's preprocessor environment (falling back to the base module's
    /// reachable declarations in an adopted CFE module), requiring `Экспорт` in every checked
    /// caller `(env, Сервер)` mode. Arguments have already been inferred by `infer_call`.
    pub(super) fn infer_self_common_module_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> TypeId {
        let mut reachable = self.find_reachable_local_methods(method_name);
        if reachable.is_empty() && self.find_local_method(method_name).is_none() {
            let resolver = self.get_resolver();
            match resolver.resolve_qualified_method_declarations(self.db, module_name, method_name)
            {
                Ok(found) => {
                    let mut has_any_decl = false;
                    for body_decls in found.bodies {
                        for method_id in body_decls {
                            if let Some(decl) = self.db.interface_method(method_id) {
                                has_any_decl = true;
                                if self.is_method_reachable_here(&decl) {
                                    reachable.push(decl);
                                }
                            }
                        }
                        if has_any_decl {
                            break;
                        }
                    }
                    if reachable.is_empty() && !has_any_decl && found.incomplete_tail {
                        return self.db.unknown();
                    }
                }
                Err(hir_def::resolver::QualifiedMethodError::BodyUnread) => {
                    return self.db.unknown();
                }
                Err(
                    hir_def::resolver::QualifiedMethodError::NotFound
                    | hir_def::resolver::QualifiedMethodError::NotVisibleInConfigs,
                ) => {}
            }
        }
        if reachable.is_empty() {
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
                let decl_modes = |m: &hir_def::module_interface::MethodDecl| {
                    let dir = m
                        .directives
                        .iter()
                        .find(|d| hir_def::execution_env::is_compilation_directive(d))
                        .copied();
                    let mask = hir_def::execution_env::directive_env(
                        dir,
                        bsl_metadata::ModuleType::CommonModule,
                        &opts,
                    );
                    (m.preproc_server_true & mask, m.preproc_server_false & mask)
                };
                let checked = self.body_env & self.checked_env;
                let need_st = checked & self.possible_server_true;
                let need_sf = checked & self.possible_server_false;
                let (exports_st, exports_sf) =
                    exports.iter().fold((EnvFlags::EMPTY, EnvFlags::EMPTY), |(st, sf), m| {
                        let (mst, msf) = decl_modes(m);
                        (st | mst, sf | msf)
                    });
                let missing_st = need_st.without(exports_st);
                let missing_sf = need_sf.without(exports_sf);
                let missing = missing_st | missing_sf;
                if !missing.is_empty() {
                    let (non_st, non_sf) = reachable.iter().filter(|m| !m.is_export).fold(
                        (EnvFlags::EMPTY, EnvFlags::EMPTY),
                        |(st, sf), m| {
                            let (mst, msf) = decl_modes(m);
                            (st | mst, sf | msf)
                        },
                    );
                    if missing_st.intersects(non_st) || missing_sf.intersects(non_sf) {
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                            expr: callee,
                            receiver_name: module_name.clone(),
                            method_name: method_name.clone(),
                            kind: UnresolvedMethodKind::MethodNotExport,
                        });
                    } else {
                        self.push_inference_diagnostic(
                            InferenceDiagnostic::UnavailableInEnvironment {
                                expr: callee,
                                name: method_name.clone(),
                                member_kind: EnvMemberKind::Method,
                                missing,
                            },
                        );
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
