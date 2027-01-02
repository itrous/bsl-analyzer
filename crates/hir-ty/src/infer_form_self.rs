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

pub(super) fn routed_inference_context<'db>(
    db: &'db dyn crate::db::HirDatabase,
    file_id: vfs::FileId,
    owner: hir_def::DefWithBodyId,
    effective: Option<hir_def::effective_module::EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> Option<InferenceContext<'db>> {
    if effective.is_some_and(|route| route.ext_file(db) != file_id)
        || weaving.is_some_and(|route| route.ext_file(db) != file_id)
    {
        return None;
    }
    // A physical method's proofs must not depend on other bodies or their offsets.
    // Weaving changes the resolver but keeps the physical lowering.
    let body = if let Some(eid) = effective {
        let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
        match owner {
            hir_def::DefWithBodyId::Method(key) => {
                Arc::clone(&bodies.lower_result(key)?.result.body)
            }
            hir_def::DefWithBodyId::ModuleCode => Arc::clone(bodies.module_code_arc()?),
        }
    } else {
        match owner {
            hir_def::DefWithBodyId::Method(local_id) => {
                let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
                Arc::clone(&db.method_lower(hir_def::MethodIdInput::new(db, method))?.body)
            }
            hir_def::DefWithBodyId::ModuleCode => {
                let lower = hir_def::queries::module_code_lower_query(
                    db,
                    base_db::FileIdInput::new(db, file_id),
                );
                Arc::clone(&lower.body)
            }
        }
    };
    let context = if let Some(eid) = effective {
        let changed = matches!(owner, hir_def::DefWithBodyId::Method(key)
            if hir_def::effective_module::changed_method_keys(db, eid).contains(&key));
        let mut ctx = InferenceContext::new_effective(
            db,
            eid.base_file(db),
            changed.then_some(eid.ext_file(db)),
            hir_def::effective_module::module_interface_effective(db, eid),
            owner,
            &body,
        );
        ctx.apply_routed_env(effective_body_env(db, eid, owner));
        ctx
    } else if let Some(wid) = weaving {
        let mut ctx = InferenceContext::new_weaving(
            db,
            file_id,
            hir_def::ModuleId::new(wid.base_file(db)),
            owner,
            &body,
        );
        let facts = super::weaving_proceed_facts(db, wid);
        ctx.apply_routed_env(weaving_body_env(db, wid, &facts, owner));
        ctx
    } else {
        InferenceContext::new_impl(
            db,
            file_id,
            None,
            owner,
            InferenceContext::own_flow(owner, &body),
            false,
        )
    };
    Some(context)
}

/// Compilation modes of `owner` in `file_id`, narrowed by any active effective
/// (`&ИзменениеИКонтроль`) or weaving (`&Перед`/`&После`/`&Вместо`) route.
pub fn routed_owner_compilation_modes<'db>(
    db: &'db dyn crate::db::HirDatabase,
    file_id: vfs::FileId,
    owner: hir_def::DefWithBodyId,
    effective: Option<hir_def::effective_module::EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> hir_def::execution_env::CompilationModes {
    let mut modes = if let Some(eid) = effective.filter(|r| r.ext_file(db) == file_id) {
        let changed = matches!(
            owner,
            hir_def::DefWithBodyId::Method(local_id)
                if super::effective_changed_methods(db, eid).contains(&local_id)
        );
        let context_file = if changed { file_id } else { eid.base_file(db) };
        let interface = hir_def::effective_module::module_interface_effective(db, eid);
        let m = InferenceContext::owner_compilation_modes_for(
            db,
            context_file,
            Some(&interface),
            owner,
        )
        .1;
        effective_body_env(db, eid, owner).narrow_modes(m)
    } else {
        InferenceContext::owner_compilation_modes_for(db, file_id, None, owner).1
    };
    if let Some(wid) = weaving.filter(|r| r.ext_file(db) == file_id) {
        let facts = super::weaving_proceed_facts(db, wid);
        modes = weaving_body_env(db, wid, &facts, owner).narrow_modes(modes);
    }
    modes
}

fn narrow_modes_by_directive(
    meta: &hir_def::ModuleMetadata,
    directive: Option<hir_def::item_tree::AnnotationKind>,
    modes: &mut hir_def::execution_env::CompilationModes,
) {
    use hir_def::item_tree::AnnotationKind as A;
    if meta.is_ordinary_form_module() {
        return;
    }
    match directive {
        Some(A::AtServer | A::AtServerNoContext) => {
            modes.desktop[0] = EnvFlags::EMPTY;
            modes.mobile &= hir_def::execution_env::MOBILE_SERVER;
        }
        Some(A::AtClient)
            if matches!(
                meta.module_type,
                bsl_metadata::ModuleType::FormModule | bsl_metadata::ModuleType::CommandModule
            ) =>
        {
            modes.desktop[1] = EnvFlags::EMPTY;
            modes.mobile &= hir_def::execution_env::MOBILE_APP_CLIENT;
        }
        _ => {}
    }
}

/// Definite and possible compilation modes for `decl` across all platform runtimes,
/// narrowing server/client directives outside ordinary forms to their side's modes.
pub(super) fn method_all_runtime_modes(
    meta: &hir_def::ModuleMetadata,
    decl: &hir_def::MethodDecl,
) -> (hir_def::execution_env::CompilationModes, hir_def::execution_env::CompilationModes) {
    let (mut def, mut pos) = decl.preproc_modes.method_modes(meta, &decl.directives);
    let dir =
        decl.directives.iter().copied().find(hir_def::execution_env::is_compilation_directive);
    narrow_modes_by_directive(meta, dir, &mut def);
    narrow_modes_by_directive(meta, dir, &mut pos);
    (def, pos)
}

impl InferenceContext<'_> {
    /// Possible execution environments, `(Сервер = true, Сервер = false)` mode masks, and mobile
    /// runtime mask for `owner`: module metadata and compilation options come from `file_id`,
    /// while method declarations come from `local_symbols` (the spliced effective interface in
    /// `new_effective`) when present and from `db.interface_method` otherwise.
    pub(super) fn owner_possible_env_modes_for(
        db: &dyn crate::db::HirDatabase,
        file_id: vfs::FileId,
        local_symbols: Option<&hir_def::ModuleInterface>,
        owner: hir_def::DefWithBodyId,
    ) -> (Option<EnvFlags>, EnvFlags, EnvFlags) {
        let (possible, modes) =
            Self::owner_compilation_modes_for(db, file_id, local_symbols, owner);
        (possible, modes.desktop[1], modes.desktop[0])
    }

    pub(super) fn owner_compilation_modes_for(
        db: &dyn crate::db::HirDatabase,
        file_id: vfs::FileId,
        local_symbols: Option<&hir_def::ModuleInterface>,
        owner: hir_def::DefWithBodyId,
    ) -> (Option<EnvFlags>, hir_def::execution_env::CompilationModes) {
        let opts = db.env_options_for_file(file_id);
        let metadata = db.module_metadata(hir_def::ModuleId::new(file_id));
        let (possible, decl_modes, decl_directives) = match owner {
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
                (
                    possible,
                    decl.map(|d| d.preproc_modes),
                    decl.map(|d| d.directives.to_vec()).unwrap_or_default(),
                )
            }
            hir_def::DefWithBodyId::ModuleCode => (
                crate::method_environment::possible_declaration_env(
                    db, file_id, &metadata, None, &opts,
                ),
                None,
                Vec::new(),
            ),
        };
        let decl_directive =
            decl_directives.iter().copied().find(hir_def::execution_env::is_compilation_directive);
        let base = possible.unwrap_or_else(|| {
            if let Some(dir) = decl_directive {
                hir_def::execution_env::directive_env(
                    Some(dir),
                    metadata.module_type,
                    &hir_def::execution_env::EnvOptions::all_runtimes(),
                )
            } else {
                EnvFlags::ALL
            }
        });
        let all_runtimes_env = match owner {
            hir_def::DefWithBodyId::Method(_) => hir_def::execution_env::possible_body_env(
                &metadata,
                &decl_directives,
                &hir_def::execution_env::EnvOptions::all_runtimes(),
            ),
            hir_def::DefWithBodyId::ModuleCode => hir_def::execution_env::possible_module_code_env(
                &metadata,
                &hir_def::execution_env::EnvOptions::all_runtimes(),
            ),
        };
        let mobile_env = if all_runtimes_env.is_empty() {
            decl_directive.map_or(EnvFlags::ALL, |dir| {
                hir_def::execution_env::directive_env(
                    Some(dir),
                    metadata.module_type,
                    &hir_def::execution_env::EnvOptions::all_runtimes(),
                )
            })
        } else {
            all_runtimes_env
        };
        let (st, sf) = hir_def::execution_env::initial_server_mode_envs(base);
        let mobile = hir_def::execution_env::mobile_mask_for_env(mobile_env);
        let mut modes = hir_def::execution_env::CompilationModes { desktop: [sf, st], mobile };
        narrow_modes_by_directive(&metadata, decl_directive, &mut modes);
        if let Some(decl_modes) = decl_modes {
            modes = modes.intersection(decl_modes.possible_modes());
        }
        (possible, modes)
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
        if crate::this_object_attr::is_writable_this_object_member(self.db, resolver, name)
            || crate::this_object_attr::is_writable_this_record_set_member(self.db, resolver, name)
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

    /// Whether `decl` is not dropped by a preprocessor contradiction and can compile in at least
    /// one `(env, server)` or mobile mode reachable by the current statement.
    pub(super) fn is_method_reachable_here(
        &self,
        decl: &hir_def::module_interface::MethodDecl,
    ) -> bool {
        if decl.preproc_contradiction {
            return false;
        }
        let mut here_modes = hir_def::execution_env::CompilationModes {
            desktop: [self.possible_server_false, self.possible_server_true],
            mobile: self.possible_mobile,
        };
        let meta = self.db.module_metadata(hir_def::ModuleId::new(self.context_file_id));
        let base_env = hir_def::execution_env::module_base_env(
            &meta,
            &hir_def::execution_env::EnvOptions::all_runtimes(),
        );
        let module_may_have_server = base_env.is_empty() || base_env.intersects(EnvFlags::SERVER);
        let remote_server = module_may_have_server
            && hir_def::execution_env::local_server_call_is_remote(meta.module_type)
            && (meta.common_module.as_deref().is_some_and(|cm| cm.is_server_call())
                || decl.directives.iter().any(|d| {
                    matches!(
                        d,
                        hir_def::item_tree::AnnotationKind::AtServer
                            | hir_def::item_tree::AnnotationKind::AtServerNoContext
                    )
                }));
        if remote_server {
            here_modes = here_modes.with_remote_server_call();
        }
        let decl_modes = decl.preproc_modes.possible_modes();
        let mobile_overlaps = (decl_modes.mobile & here_modes.mobile) != 0;
        let desktop_empty = here_modes.desktop[0].is_empty() && here_modes.desktop[1].is_empty();
        let mode_overlaps = if desktop_empty {
            here_modes.mobile == 0 || mobile_overlaps
        } else {
            !here_modes.intersection(decl_modes).is_empty()
        };
        let caller_env = self.possible_env
            | if remote_server {
                here_modes.desktop[1] & EnvFlags::SERVER
            } else {
                EnvFlags::EMPTY
            };
        let env_overlaps = !self.possible_env_known
            || (decl.preproc_env | decl.preproc_undecided).intersects(caller_env)
            || mobile_overlaps;
        env_overlaps && mode_overlaps
    }

    /// All declarations of `name` in this module (or its effective extension / weaving base)
    /// that are reachable in the current compilation mode.
    pub(super) fn find_reachable_local_methods(
        &self,
        name: &Name,
    ) -> Vec<Arc<hir_def::module_interface::MethodDecl>> {
        let key = intern::NormName::intern(name.as_str());
        let mut out = Vec::new();
        let collect_in_module =
            |module: hir_def::ModuleId,
             out: &mut Vec<Arc<hir_def::module_interface::MethodDecl>>| {
                if self.db.interface_method_named(module, name).is_none() {
                    return;
                }
                let mut ordinal = 0u32;
                while let Some(decl) = self.db.interface_method(hir_def::MethodId {
                    module,
                    local_id: hir_def::MethodKey { name: key, ordinal },
                }) {
                    if self.is_method_reachable_here(&decl) {
                        out.push(decl);
                    }
                    ordinal += 1;
                }
            };
        match &self.local_symbols {
            Some(symbols) => {
                for m in symbols.find_methods(name) {
                    if self.is_method_reachable_here(m) {
                        out.push(Arc::new(m.clone()));
                    }
                }
                if out.is_empty() {
                    if let Some(ext) = self.effective_extension {
                        collect_in_module(ext, &mut out);
                    }
                }
            }
            None => collect_in_module(hir_def::ModuleId::new(self.context_file_id), &mut out),
        }
        if out.is_empty() {
            if let Some(base) = self.weaving_base {
                collect_in_module(base, &mut out);
            }
        }
        out
    }

    /// Whether `module` has any exported declaration of `name` whose own
    /// module+directive compilation modes overlap the current statement's modes.
    /// Returns `None` if no interface declaration is found (e.g. unread module).
    pub(super) fn has_reachable_export(
        &self,
        module: hir_def::ModuleId,
        name: &Name,
    ) -> Option<bool> {
        let key = intern::NormName::intern(name.as_str());
        let meta = self.db.module_metadata(module);
        let mut here_modes = hir_def::execution_env::CompilationModes {
            desktop: [self.possible_server_false, self.possible_server_true],
            mobile: self.possible_mobile,
        };
        if meta.common_module.as_deref().is_some_and(|cm| cm.is_server_call()) {
            here_modes = here_modes.with_remote_server_call();
        }
        let mut ordinal = 0u32;
        let mut saw_any = false;
        while let Some(decl) = self.db.interface_method(hir_def::MethodId {
            module,
            local_id: hir_def::MethodKey { name: key, ordinal },
        }) {
            saw_any = true;
            ordinal += 1;
            if !decl.is_export || decl.preproc_contradiction {
                continue;
            }
            let (_, decl_modes) = method_all_runtime_modes(&meta, &decl);
            let mode_overlaps = if here_modes.is_empty() {
                !self.possible_env_known
            } else {
                !here_modes.intersection(decl_modes).is_empty()
            };
            if mode_overlaps {
                return Some(true);
            }
        }
        saw_any.then_some(false)
    }

    pub(crate) fn is_call_name_shadowed(&mut self, name: &Name) -> bool {
        // Variables are NOT asked: BSL keeps names of variables and of methods
        // apart, so `Имя(...)` is looked up among methods even where a local
        // `Имя` exists.
        let key = intern::NormName::intern(name.as_str());
        if self.bare_module_method_exists(name) {
            return true;
        }
        self.global_export_map().get(&key).is_some_and(|export| {
            export
                .all_modules
                .iter()
                .any(|&module| self.has_reachable_export(module, name).unwrap_or(true))
        })
    }

    pub(super) fn is_guard_call_shadowed(&mut self, name: &Name) -> bool {
        let key = intern::NormName::intern(name.as_str());
        self.is_call_name_shadowed(name)
            || self.global_surface_partly_unknown
            || self.torn_exports.contains(&key)
            || self.local_torn_method_shadows(key)
            || self.implicit_self_call_surface_partly_unknown(name)
            || self.bare_receiver_shadows_global_call(name, 1)
    }

    pub(super) fn local_torn_method_shadows(&self, key: intern::NormName) -> bool {
        self.local_symbols.as_deref().is_some_and(|s| s.has_torn_method(key))
            || [
                Some(self.context_file_id),
                self.weaving_base.map(|m| m.file_id),
                self.effective_extension.map(|m| m.file_id),
            ]
            .into_iter()
            .flatten()
            .any(|file| super::torn_method_names(self.db, file).contains(&key))
    }

    pub(super) fn implicit_self_call_surface_partly_unknown(&self, name: &Name) -> bool {
        match self.implicit_self_surface() {
            super::ImplicitSelfSurface::OrdinaryForm { owner, .. } => {
                self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1)
            }
            super::ImplicitSelfSurface::OrdinaryFormRead { main, .. } => match main {
                crate::form_self::OrdinaryFormReadMain::Register { kind, name: reg }
                    if kind != hir_def::ty::MetadataKind::InformationRegisterRecordManager =>
                {
                    crate::field_enum::register_parent_for_kind(kind).is_some_and(|mdo_type| {
                        matches!(
                            self.get_resolver()
                                .resolve_record_set_module_method(self.db, mdo_type, &reg, name),
                            Err(hir_def::resolver::QualifiedMethodError::BodyUnread)
                        )
                    })
                }
                _ => false,
            },
            super::ImplicitSelfSurface::Unreadable => {
                self.get_resolver().module_id().is_some_and(|id| {
                    self.db.module_metadata(id).module_type != bsl_metadata::ModuleType::Unknown
                })
            }
            _ => false,
        }
    }

    pub(super) fn ordinary_form_read_owns_method(
        &self,
        types: &[&'static str],
        main: &crate::form_self::OrdinaryFormReadMain,
        name: &Name,
    ) -> bool {
        let data = bsl_platform::PlatformData::instance();
        types.iter().any(|ty| data.get_method(ty, name.as_str()).is_some())
            || match main {
                crate::form_self::OrdinaryFormReadMain::OwnOnly { .. } => false,
                crate::form_self::OrdinaryFormReadMain::List { english_head } => {
                    data.get_method(english_head, name.as_str()).is_some()
                }
                crate::form_self::OrdinaryFormReadMain::Register { kind, name: reg } => {
                    kind.platform_prefix()
                        .or_else(|| kind.bare_platform_type())
                        .is_some_and(|t| data.get_method(t, name.as_str()).is_some())
                        || (*kind != hir_def::ty::MetadataKind::InformationRegisterRecordManager
                            && crate::field_enum::register_parent_for_kind(*kind).is_some_and(
                                |mdo_type| {
                                    self.get_resolver()
                                        .resolve_record_set_module_method(
                                            self.db, mdo_type, reg, name,
                                        )
                                        .is_ok_and(|method| {
                                            self.has_reachable_export(method.method_id.module, name)
                                                .unwrap_or(method.is_export)
                                        })
                                },
                            ))
                }
            }
    }

    pub(super) fn apply_routed_env(&mut self, routed: RoutedEnv) {
        self.routed_env = Some(routed);
        if routed.configured.is_some() {
            let narrowed = routed.narrow_modes(hir_def::execution_env::CompilationModes {
                desktop: [self.possible_server_false, self.possible_server_true],
                mobile: self.possible_mobile,
            });
            self.possible_server_false = narrowed.desktop[0];
            self.possible_server_true = narrowed.desktop[1];
            self.possible_mobile = narrowed.mobile;
            if narrowed.is_empty() {
                self.in_dead_mode = true;
            }
        }
    }
}

/// Routed inference disables ordinary availability checks. Both projections
/// still need the same source declaration, but notifications deliberately
/// consider clients that the current compilation configuration may exclude.
#[derive(Clone, Copy)]
pub(super) struct RoutedEnv {
    pub(super) without_form: bool,
    pub(super) notify_definite: hir_def::execution_env::EnvFlags,
    pub(super) notify_possible: hir_def::execution_env::EnvFlags,
    pub(super) configured: Option<super::ModeMasks>,
    pub(super) mobile: u8,
}

impl RoutedEnv {
    const UNKNOWN: Self = Self {
        without_form: false,
        notify_definite: hir_def::execution_env::EnvFlags::EMPTY,
        notify_possible: hir_def::execution_env::EnvFlags::ALL,
        configured: None,
        mobile: hir_def::execution_env::MOBILE_ALL,
    };

    pub(super) fn narrow_modes(
        self,
        mut modes: hir_def::execution_env::CompilationModes,
    ) -> hir_def::execution_env::CompilationModes {
        if let Some([sf, st]) = self.configured {
            modes.desktop[0] = modes.desktop[0] & sf;
            modes.desktop[1] = modes.desktop[1] & st;
            modes.mobile &= self.mobile;
        }
        modes
    }

    fn for_declaration(
        db: &dyn crate::db::HirDatabase,
        module: hir_def::ModuleId,
        declaration: Option<&hir_def::MethodDecl>,
    ) -> Self {
        use hir_def::execution_env;
        let metadata = db.module_metadata(module);
        let options = crate::method_environment::notify_env_options();
        let configured = crate::method_environment::possible_declaration_env(
            db,
            module.file_id,
            &metadata,
            declaration,
            &db.env_options_for_file(module.file_id),
        );
        let Some(decl) = declaration else {
            let all_env = execution_env::possible_module_code_env(
                &metadata,
                &execution_env::EnvOptions::all_runtimes(),
            );
            let mobile = execution_env::mobile_mask_for_env(if all_env.is_empty() {
                EnvFlags::ALL
            } else {
                all_env
            });
            return Self {
                without_form: false,
                notify_definite: execution_env::module_code_env(&metadata, &options),
                notify_possible: execution_env::possible_module_code_env(&metadata, &options),
                configured: configured.map(|env| [env; 2]),
                mobile,
            };
        };
        if decl.preproc_contradiction {
            return Self {
                without_form: false,
                notify_definite: EnvFlags::EMPTY,
                notify_possible: EnvFlags::EMPTY,
                configured: Some([EnvFlags::EMPTY; 2]),
                mobile: 0,
            };
        }
        let possible = decl.preproc_env | decl.preproc_undecided;
        let (_, modes) = method_all_runtime_modes(&metadata, decl);
        Self {
            without_form: !crate::method_environment::method_has_form_context(Some(decl)),
            notify_definite: execution_env::body_env(&metadata, &decl.directives, &options)
                & decl.preproc_env,
            notify_possible: execution_env::possible_body_env(
                &metadata,
                &decl.directives,
                &options,
            ) & possible,
            configured: configured.map(|env| decl.preproc_modes.possible.map(|mask| env & mask)),
            mobile: modes.mobile,
        }
    }
}

fn paired_env_module(
    db: &dyn crate::db::HirDatabase,
    base_module: hir_def::ModuleId,
    ext_module: hir_def::ModuleId,
) -> hir_def::ModuleId {
    if db.module_metadata(ext_module).common_module.is_some() {
        ext_module
    } else {
        base_module
    }
}

pub(super) fn effective_body_env(
    db: &dyn crate::db::HirDatabase,
    eid: hir_def::effective_module::EffectiveModuleId<'_>,
    owner: hir_def::DefWithBodyId,
) -> RoutedEnv {
    let base_module = hir_def::ModuleId::new(eid.base_file(db));
    let ext_module = hir_def::ModuleId::new(eid.ext_file(db));
    let changed = matches!(
        owner,
        hir_def::DefWithBodyId::Method(local_id)
            if super::effective_changed_methods(db, eid).contains(&local_id)
    );
    let context_module =
        if changed { paired_env_module(db, base_module, ext_module) } else { base_module };
    match owner {
        hir_def::DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: base_module, local_id };
            let interface = hir_def::effective_module::module_interface_effective(db, eid);
            let Some(declaration) = interface.find_method_by_id(method) else {
                return RoutedEnv::UNKNOWN;
            };
            RoutedEnv::for_declaration(db, context_module, Some(declaration))
        }
        hir_def::DefWithBodyId::ModuleCode => RoutedEnv::for_declaration(db, context_module, None),
    }
}

pub(super) fn weaving_body_env(
    db: &dyn crate::db::HirDatabase,
    wid: hir_def::weaving::WeavingModuleId<'_>,
    facts: &super::WeavingProceedFacts,
    owner: hir_def::DefWithBodyId,
) -> RoutedEnv {
    let ext_file = wid.ext_file(db);
    let base_file = wid.base_file(db);
    let base_module = hir_def::ModuleId::new(base_file);
    let ext_module = hir_def::ModuleId::new(ext_file);
    let target_meta_module = paired_env_module(db, base_module, ext_module);
    let hir_def::DefWithBodyId::Method(local_id) = owner else {
        return RoutedEnv::for_declaration(db, target_meta_module, None);
    };

    let ext_method = hir_def::MethodId { module: ext_module, local_id };
    let Some(ext_declaration) = db.interface_method(ext_method) else {
        return RoutedEnv::UNKNOWN;
    };
    let Some(interception) = facts.interceptions.get(&local_id) else {
        return RoutedEnv::for_declaration(db, target_meta_module, Some(&ext_declaration));
    };
    let ext_possible = ext_declaration.preproc_env | ext_declaration.preproc_undecided;
    let declarations =
        db.module_interface_ref(base_module).find_methods(&Name::new(&interception.target));
    let Some((first, rest)) = declarations.split_first() else {
        return RoutedEnv::UNKNOWN;
    };
    let base = RoutedEnv::for_declaration(db, target_meta_module, Some(first));
    let mut configured = base.configured;
    let mut configured_mobile = base.mobile;
    let ext_modes = ext_declaration.preproc_modes.possible;
    let (_, ext_all_modes) =
        method_all_runtime_modes(&db.module_metadata(target_meta_module), &ext_declaration);
    let ext_mobile = ext_all_modes.mobile;
    let may_have_form = |env: RoutedEnv| {
        !env.without_form
            && (env
                .configured
                .is_none_or(|masks| masks.into_iter().zip(ext_modes).any(|(a, b)| a.intersects(b)))
                || (env.mobile & ext_mobile) != 0)
    };
    let mut without_form = !may_have_form(base);
    for decl in rest {
        let other = RoutedEnv::for_declaration(db, target_meta_module, Some(decl));
        configured = configured.zip(other.configured).map(|(a, b)| [a[0] | b[0], a[1] | b[1]]);
        configured_mobile |= other.mobile;
        without_form &= !may_have_form(other);
    }
    RoutedEnv {
        without_form,
        notify_definite: base.notify_definite & ext_declaration.preproc_env,
        notify_possible: base.notify_possible & ext_possible,
        configured: configured.map(|env| [env[0] & ext_modes[0], env[1] & ext_modes[1]]),
        mobile: configured_mobile & ext_mobile,
    }
}

/// Whether `owner` in a weaving extension module has access to its form's implicit context,
/// accounting for compilation directives inherited from the intercepted base method.
pub fn weaving_owner_has_form_context(
    db: &dyn crate::db::HirDatabase,
    wid: hir_def::weaving::WeavingModuleId<'_>,
    owner: hir_def::DefWithBodyId,
) -> bool {
    if !crate::method_environment::owner_has_form_context(db, wid.ext_file(db), owner) {
        return false;
    }
    let facts = super::weaving_proceed_facts_for_notify(db, wid);
    !weaving_body_env(db, wid, &facts, owner).without_form
}
