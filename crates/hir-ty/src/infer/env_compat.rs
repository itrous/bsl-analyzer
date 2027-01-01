use super::*;

static DEPRECATED_PLATFORM_MEMBER_OWNERS: Lazy<FxHashSet<String>> = Lazy::new(|| {
    let mut owners = FxHashSet::default();
    for entry in deprecation::registry().entries() {
        if !matches!(entry.element_kind, ElementKind::Method | ElementKind::Property) {
            continue;
        }
        if let Some(owner) = entry.owner {
            owners.insert(owner.ru.fold_lower());
            if !owner.en.is_empty() {
                owners.insert(owner.en.fold_lower());
            }
        }
    }
    owners
});

impl<'db> InferenceContext<'db> {
    fn exact_platform_owner(&self, ty: TypeId) -> Option<Name> {
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(ty) else {
            return None;
        };
        Some(Name::new(facet.name.as_str()))
    }

    /// Report a resolved platform member that is missing from some of the
    /// environments this body runs in. Free when nothing is wrong: one u8
    /// mask compare against availability already carried by the lookup
    /// result. `#Если` branches narrow the body mask per their condition
    /// (see the `Stmt::PreprocIf` arm); the check is skipped when either
    /// side is unknown.
    pub(super) fn check_member_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        member_env: hir_def::execution_env::EnvFlags,
        member_kind: EnvMemberKind,
    ) {
        if self.body_env.is_empty() || member_env.is_empty() {
            return;
        }
        let missing = self.body_env.without(member_env) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnavailableInEnvironment {
            expr,
            name: name.clone(),
            member_kind,
            missing,
        });
    }

    /// Report `Новый <Имя>` whose name the platform does not know. Silent unless the
    /// served help lists the platform's types in full and is not older than the
    /// project's target release (a newer release may add types the list lacks),
    /// and where nothing compiles the code.
    pub(super) fn check_unknown_constructed_type(&mut self, expr: ExprId, name: &Name) {
        let raw = name.as_str();
        if raw.is_empty()
            || raw.contains('.')
            || self.in_uncompiled_branch
            || self.in_dead_branch
            || self.module_compiles_nowhere()
            || !TyLoweringContext::bare_name_is_unmodelled(raw)
            || crate::platform_type_name::is_known_non_corpus_type_name(raw)
            || crate::platform_type_name::is_legacy_platform_type_name(raw)
        {
            return;
        }
        let platform = bsl_platform::PlatformDataInner::instance();
        let target = self.db.target_platform_version();
        let removed_type =
            platform.get_type(raw).is_some_and(|ty| ty.is_removed_in(target.as_deref()));
        if !platform.serves_complete_type_list()
            || (!removed_type
                && (platform.get_type(raw).is_some() || !platform.get_constructors(raw).is_empty()))
        {
            return;
        }
        let served = platform.help_origin().and_then(|origin| origin.platform_version.as_deref());
        if !served_help_covers_target(served, target.as_deref()) {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnknownTypeInNew {
            expr,
            name: name.clone(),
        });
    }

    /// The release this module must still compile on: the project's
    /// `min_platform_version`. The compatibility mode does not lower it — a mode
    /// hides 30 named globals at measured thresholds, not everything newer than
    /// the mode — and is judged by its own check, [`Self::check_compat_mode`].
    pub(super) fn effective_min_platform(&self) -> Option<bsl_platform::PlatformVersion> {
        self.min_platform
    }

    /// Report a resolved platform member that `introduced` dates after the
    /// effective minimum release. Silent when either version is unknown and where
    /// nothing compiles the code (an uncompiled `#Если` branch, a method or a module
    /// compiled nowhere) — the same places a missing name cannot fail the module.
    pub(super) fn check_min_platform(
        &mut self,
        expr: ExprId,
        name: &Name,
        introduced: impl FnOnce() -> Option<bsl_platform::PlatformVersion>,
    ) {
        let Some(minimum) = self.effective_min_platform() else {
            return;
        };
        let Some(introduced) = introduced() else {
            return;
        };
        if !introduced.release_newer_than(minimum) {
            return;
        }
        if self.in_uncompiled_branch || self.in_dead_branch || self.module_compiles_nowhere() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::PlatformMemberNewerThanMinVersion {
            expr,
            name: name.clone(),
            introduced,
            minimum,
        });
    }

    /// Report a platform name the compatibility mode hides: `visible_from` is the
    /// first mode that sees it ([`crate::compat_mode`]). Silent without a known mode,
    /// in an uncompiled `#Если` branch and in a module compiled nowhere.
    pub(super) fn check_compat_mode(
        &mut self,
        expr: ExprId,
        name: &Name,
        visible_from: impl FnOnce() -> Option<bsl_platform::PlatformVersion>,
    ) {
        let Some(mode) = self.compat_mode else {
            return;
        };
        let Some(visible_from) = visible_from() else {
            return;
        };
        if !visible_from.release_newer_than(mode) {
            return;
        }
        if self.in_uncompiled_branch || self.module_compiles_nowhere() {
            return;
        }
        self.push_inference_diagnostic(
            InferenceDiagnostic::PlatformMemberHiddenByCompatibilityMode {
                expr,
                name: name.clone(),
                mode,
                visible_from,
            },
        );
    }

    /// [`Self::check_compat_mode`] for a property of a value typed as exactly one
    /// platform type.
    pub(super) fn check_compat_mode_type_member(
        &mut self,
        expr: ExprId,
        receiver_ty: TypeId,
        member: &Name,
    ) {
        if self.compat_mode.is_none() {
            return;
        }
        // `Новый Запрос` is typed as the query kind, not as a plain platform object.
        let owner = match self.db.lookup_type(receiver_ty) {
            TypeKind::Query { .. } => Some(Name::new("Запрос")),
            _ => self.exact_platform_owner(receiver_ty),
        };
        let Some(owner) = owner else {
            return;
        };
        self.check_compat_mode(expr, member, || {
            crate::compat_mode::hidden_type_member(owner.as_str(), member.as_str())
        });
    }

    /// [`Self::check_min_platform`] for a member of `receiver_ty`, judged only when
    /// the receiver is exactly one platform type.
    pub(super) fn check_min_platform_type_member(
        &mut self,
        expr: ExprId,
        receiver_ty: TypeId,
        member: &Name,
        is_property: bool,
    ) {
        if self.min_platform.is_none() {
            return;
        }
        let Some(owner) = self
            .exact_platform_owner(receiver_ty)
            .or_else(|| self.closed_platform_type_candidate(receiver_ty).map(|n| Name::new(&n)))
        else {
            return;
        };
        self.check_min_platform(expr, member, || {
            crate::min_platform::type_member(owner.as_str(), member.as_str(), is_property)
        });
    }

    pub(super) fn is_platform_member_removed(
        &self,
        ty: TypeId,
        member: &Name,
        is_property: bool,
    ) -> bool {
        let target = self.db.target_platform_version();
        let Some(target) = target.as_deref() else {
            return false;
        };
        let Some(owner) = self.closed_platform_type_candidate(ty) else {
            return false;
        };
        let data = bsl_platform::PlatformDataInner::instance();
        if is_property {
            data.get_property(&owner, member.as_str())
                .is_some_and(|prop| prop.is_removed_in(Some(target)))
        } else {
            data.get_method(&owner, member.as_str())
                .is_some_and(|method| method.is_removed_in(Some(target)))
        }
    }

    /// True when a bare manager-collection name is shadowed by a user symbol
    /// and thus does not denote the platform global: a body binding (`Перем`,
    /// parameter, loop variable), a module-level variable or method, a form
    /// attribute or form-self property, an implicit `ЭтотОбъект`/record-set
    /// member, or a workspace common module.
    ///
    /// A plain assignment does NOT shadow. `Справочники = Новый Структура` does
    /// not declare a local: the name belongs to a Global-context property, and
    /// the platform refuses the write rather than creating a variable, so the
    /// name keeps denoting the collection throughout the body. Only a DECLARED
    /// owner takes it. Shadowing is preprocessor-blind, like every other
    /// shadowing decision in inference.
    pub(super) fn manager_collection_shadowed(&mut self, name: &Name) -> bool {
        self.body_declares_binding(name) || self.bare_global_claimed(name)
    }

    /// `bare_global_name_claim` found an owner of `name` outside the body.
    pub(super) fn bare_global_claimed(&mut self, name: &Name) -> bool {
        let key = NormName::intern(name.as_str());
        if let Some(cached) = self.shadowed_root_names.get(&key) {
            return *cached;
        }
        let resolver = self.get_resolver();
        let claimed = crate::platform_global_lookup::bare_global_name_claim(
            self.db,
            &resolver,
            None,
            name,
            self.body_env,
        )
        .is_some();
        self.shadowed_root_names.insert(key, claimed);
        claimed
    }

    /// Environment check for a bare manager-collection root (`Справочники`,
    /// `Перечисления`, …). The mask compare runs first, so on the available
    /// path — every server-side body — no shadowing lookups happen at all;
    /// the resolver is consulted only when a verdict is about to be issued.
    pub(super) fn check_manager_collection_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        mdo_type: bsl_metadata::MdoType,
    ) {
        let member_env = crate::platform_global_lookup::manager_collection_env(mdo_type);
        if self.body_env.is_empty() || member_env.is_empty() {
            return;
        }
        if (self.body_env.without(member_env) & self.checked_env).is_empty() {
            return;
        }
        if self.manager_collection_shadowed(name) {
            return;
        }
        self.check_member_env(expr, name, member_env, EnvMemberKind::GlobalProperty);
    }

    pub(super) fn record_notify_constructor_environment(
        &mut self,
        expr: ExprId,
        name: &str,
        available: hir_def::execution_env::EnvFlags,
    ) {
        if bsl_platform::PlatformDataInner::instance().is_notify_description_type_name(name) {
            self.notify_constructor_environments.entry(expr).or_insert(
                NotifyConstructorEnvironment {
                    definite: self.routed_env.map_or(self.body_env, |env| env.notify_definite),
                    possible: self.routed_env.map_or(self.possible_env, |env| env.notify_possible),
                    available,
                },
            );
        }
    }

    /// The same type-availability check as the syntactic `Новый X`, for a name
    /// that arrived as a string value (`Новый("X")`, `Новый(Тип("X"))`). A
    /// qualified name denotes a configuration object rather than a platform
    /// type, and configuration objects carry no per-environment availability.
    pub(super) fn check_constructed_type_env(&mut self, expr: ExprId, name: &str) {
        if name.contains('.') {
            return;
        }
        let platform = bsl_platform::PlatformDataInner::instance();
        let Some(platform_type) = platform.get_type(name) else {
            return;
        };
        if platform.is_ambiguous_type_name(name) {
            return;
        }
        let environment =
            hir_def::execution_env::EnvFlags::from_platform_context(platform_type.context.as_ref());
        self.record_notify_constructor_environment(expr, name, environment);
        let type_name = Name::new(name);
        self.check_member_env(expr, &type_name, environment, EnvMemberKind::Type);
        self.check_min_platform(expr, &type_name, || crate::min_platform::constructed_type(name));
    }

    /// Accessibility of a cross-module call to `callee_module` (a common
    /// module): every environment this body runs in must either be one the
    /// callee is compiled for, or — for `ВызовСервера` modules — a client
    /// environment or the external connection making a remote server call.
    /// `module_name` is the name as written at the call site; `None` (a bare
    /// call to a global module's export) falls back to the module's metadata
    /// name.
    pub(super) fn check_common_module_callee_env(
        &mut self,
        expr: ExprId,
        module_name: Option<&Name>,
        callee_module: hir_def::ModuleId,
    ) {
        use hir_def::execution_env::{self, EnvFlags};
        if self.body_env.is_empty() || callee_module.file_id == self.context_file_id {
            return;
        }
        // Physical flags per callee module are cached per body: a body calling
        // the same module many times must not record a salsa dependency per
        // call.
        let cached = match self.callee_module_env.get(&callee_module.file_id) {
            Some(v) => *v,
            None => {
                let opts = self.db.env_options_for_file(callee_module.file_id);
                let metadata = self.db.module_metadata(callee_module);
                let v = metadata
                    .common_module
                    .as_ref()
                    .map(|cm| (execution_env::common_module_env(cm, &opts), cm.is_server_call()));
                self.callee_module_env.insert(callee_module.file_id, v);
                v
            }
        };
        let Some((physical_env, physical_server_call)) = cached else { return };

        let missing_with = |env: EnvFlags, server_call: bool| {
            if env.is_empty() {
                return EnvFlags::EMPTY;
            }
            let mut missing = self.body_env.without(env) & self.checked_env;
            if server_call {
                missing = missing.without(EnvFlags::SERVER_CALL_CALLERS);
            }
            missing
        };

        // Fast path on the resolved body's physical flags. An extension that
        // NARROWS an adopted module's flags slips through here as a missed
        // diagnostic — accepted: adoption in practice widens access
        // (`ВызовСервера`, client contexts), and the trade keeps the
        // configuration-scoped lookup off the hot path entirely.
        if missing_with(physical_env, physical_server_call).is_empty() {
            return;
        }

        let metadata = self.db.module_metadata(callee_module);
        let Some(physical) = metadata.common_module.as_ref() else { return };
        let name = match module_name {
            Some(name) => name.clone(),
            None => Name::new(bsl_metadata::MdObject::name(physical.as_ref())),
        };
        // The caller's own extension may adopt the module and replace its
        // flags wholesale (enable `ВызовСервера` or client contexts), so
        // before reporting, re-judge against the flags visible TO THE CALLER.
        // The physical flags stand when the provider has no configuration
        // scoping.
        let opts = self.db.env_options_for_file(self.context_file_id);
        let caller_scoped = self.db.resolve_common_module(self.context_file_id, name.as_str());
        let cm = caller_scoped.as_deref().unwrap_or(physical);
        let missing =
            missing_with(execution_env::common_module_env(cm, &opts), cm.is_server_call());
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name,
            callee_kind: EnvCalleeKind::CommonModule,
            missing,
        });
    }

    /// Accessibility of a same-module call across compilation directives.
    /// In a form or command module a client-side caller invoking a server method
    /// is the form's regular remote server call, so only the server side is a
    /// violation there: code compiled for the server cannot reach a method that
    /// exists only on the client. An object-family module has no remote call
    /// (see [`hir_def::execution_env::local_server_call_is_remote`]).
    pub(super) fn check_local_callee_envs(
        &mut self,
        expr: ExprId,
        name: &Name,
        callee_local_ids: &[hir_def::MethodKey],
    ) {
        use hir_def::execution_env::EnvFlags;
        if self.body_env.is_empty() || callee_local_ids.is_empty() {
            return;
        }
        let mut callee_env = EnvFlags::EMPTY;
        for &callee_local_id in callee_local_ids {
            let env = match self.local_callee_env.get(&callee_local_id) {
                Some(&env) => env,
                None => {
                    let opts = self.db.env_options_for_file(self.context_file_id);
                    let env = crate::method_environment::effective_method_env(
                        self.db,
                        hir_def::MethodId {
                            module: hir_def::ModuleId { file_id: self.context_file_id },
                            local_id: callee_local_id,
                        },
                        &opts,
                    );
                    self.local_callee_env.insert(callee_local_id, env);
                    env
                }
            };
            if env.is_empty() {
                return;
            }
            callee_env = callee_env | env;
        }
        if callee_env.is_empty() {
            return;
        }
        let mut missing = self.body_env.without(callee_env) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        let module_type = self
            .db
            .module_metadata(hir_def::ModuleId { file_id: self.context_file_id })
            .module_type;
        if hir_def::execution_env::local_server_call_is_remote(module_type) {
            missing = missing & EnvFlags::SERVER_SIDE;
        }
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name: name.clone(),
            callee_kind: EnvCalleeKind::LocalMethod,
            missing,
        });
    }

    pub(super) fn check_external_object_callee_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        method: hir_def::MethodId,
    ) {
        if self.body_env.is_empty() {
            return;
        }
        let options = self.db.env_options_for_file(method.module.file_id);
        let Some(environment) =
            crate::method_environment::possible_method_env(self.db, method, &options)
        else {
            return;
        };
        let missing = self.body_env.without(environment) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name: name.clone(),
            callee_kind: EnvCalleeKind::LocalMethod,
            missing,
        });
    }

    pub(super) fn push_deprecated_platform_member_diagnostic(
        &mut self,
        expr: ExprId,
        receiver_ty: TypeId,
        member_name: &Name,
        is_property: bool,
    ) {
        let Some(type_name) = self.exact_platform_owner(receiver_ty) else {
            return;
        };

        let owner_key = type_name.as_str().fold_lower();
        if !DEPRECATED_PLATFORM_MEMBER_OWNERS.contains(owner_key.as_str()) {
            return;
        }

        let lookup = if is_property {
            Lookup::property(type_name.as_str(), member_name.as_str())
        } else {
            Lookup::method(type_name.as_str(), member_name.as_str())
        };
        if deprecation::registry().lookup(lookup).is_none() {
            return;
        }

        self.push_inference_diagnostic(InferenceDiagnostic::DeprecatedPlatformMember {
            expr,
            type_name,
            member_name: member_name.clone(),
            is_property,
        });
    }
}
