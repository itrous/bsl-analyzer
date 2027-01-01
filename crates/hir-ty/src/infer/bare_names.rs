use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn infer_path_name(&mut self, name: &hir_def::Name, expr_id: ExprId) -> TypeId {
        let usage = if self.assignment_targets.contains(&expr_id) {
            BareNameUse::AssignmentTarget
        } else {
            BareNameUse::ReadValue
        };
        let resolution = self.resolve_bare_name(name, expr_id, usage);
        if usage == BareNameUse::AssignmentTarget {
            let ownership = match &resolution {
                BareNameResolution::Indeterminate { gaps }
                    if !self.implicit_self_surface_has_bare_fields()
                        || !gaps.contains(&BareNameGap::MissingImplicitReceiverSurface) =>
                {
                    BareNameResolution::Resolved {
                        ty: self.db.unknown(),
                        origin: BareNameOrigin::FlowLocal,
                        availability: hir_def::execution_env::EnvFlags::ALL,
                    }
                }
                _ => resolution.clone(),
            };
            self.assignment_target_resolutions.insert(expr_id, ownership);
        }
        if usage == BareNameUse::ReadValue {
            match &resolution {
                BareNameResolution::Resolved { ty, origin, .. } => {
                    self.bare_name_resolutions.insert(expr_id, (*origin, *ty));
                }
                BareNameResolution::Indeterminate { .. } => {
                    self.indeterminate_bare_reads.insert(expr_id);
                }
                BareNameResolution::Absent => {}
            }
        }
        if usage == BareNameUse::ReadValue
            && !self.in_dead_branch
            && matches!(
                resolution,
                BareNameResolution::Resolved {
                    origin: BareNameOrigin::FlowLocal | BareNameOrigin::UserBinding,
                    ..
                }
            )
        {
            self.local_reads.insert(expr_id);
        }
        let verdict = match &resolution {
            BareNameResolution::Resolved { .. } => BareNameVerdict::Resolved,
            BareNameResolution::Absent => BareNameVerdict::Absent,
            BareNameResolution::Indeterminate { .. } => BareNameVerdict::Indeterminate,
        };
        self.bare_name_verdicts.insert(expr_id, verdict);

        match resolution {
            BareNameResolution::Resolved { ty, .. } => ty,
            BareNameResolution::Absent => {
                // A bare call reads its callee as a value before the call channel
                // runs. That channel already leaves the callee undiagnosed when
                // the implicit receiver owns the method, and when the receiver
                // exists but its surface cannot be produced. Emitting
                // `UnresolvedName` here would accuse the same token, and with
                // the rule enabled the call channel defers to it. Silence only
                // on that callee, and only for the call channel's own silence.
                // The verdict stays `Absent`: the name is still not a value.
                if usage == BareNameUse::ReadValue
                    && !name.is_missing()
                    && !self.bare_callee_spared_by_call_channel(name)
                {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedName {
                        expr: expr_id,
                        name: name.clone(),
                    });
                }
                self.db.unknown()
            }
            BareNameResolution::Indeterminate { .. } => self.db.unknown(),
        }
    }

    /// `true` only while this read is the callee of a bare call and the call
    /// channel leaves that callee undiagnosed.
    fn bare_callee_spared_by_call_channel(&self, name: &hir_def::Name) -> bool {
        self.reading_bare_call_callee
            && (self.bare_module_method_exists(name)
                || is_undocumented_platform_global(name.as_str())
                || self.implicit_receiver_call_is_silent(name))
    }

    pub(super) fn resolve_bare_name(
        &mut self,
        name: &hir_def::Name,
        expr_id: ExprId,
        usage: BareNameUse,
    ) -> BareNameResolution {
        use hir_def::resolver::Resolution;

        debug_assert!(matches!(usage, BareNameUse::ReadValue | BareNameUse::AssignmentTarget));
        // The lowered body retains dead source for editor features, but reads in a branch
        // nothing compiles stay indeterminate so neither name nor type diagnostics fire there.
        if usage == BareNameUse::ReadValue && self.in_dead_branch {
            return BareNameResolution::Indeterminate { gaps: Vec::new() };
        }
        let resolver = self.get_resolver();
        let found =
            |ty, origin, availability| BareNameResolution::Resolved { ty, origin, availability };
        let all_env = hir_def::execution_env::EnvFlags::ALL;

        let name_lower = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let resolved = resolver.resolve_name(self.db, name);
        let resolver_says_builtin = matches!(resolved, Some(Resolution::Builtin(_)));
        let hir_sig = builtin::builtin_functions().get(name.as_str());

        // A compatible local shadows self and same-named common modules throughout the body,
        // while other names retain their existing sequential type and initialization behavior.
        let ownership = self.body_owns_bare_name_at(name, expr_id, usage);
        let body_binding_shadows = ownership.body_binding_shadows;
        let scope_sensitive = ownership.scope_sensitive;
        let assigned_in_body = ownership.assigned_in_body;
        let bodywide_local = ownership.bodywide_local;
        let user_shadows =
            matches!(resolved, Some(Resolution::Method(_)) | Some(Resolution::Variable(_)))
                || resolver.resolve_module_variable(self.db, name).is_some();

        let self_name_wins = is_self_name(&name_lower)
            && !self.self_name_is_shadowed(name, &resolver, assigned_in_body);
        if self_name_wins && (name_lower == "этотобъект" || name_lower == "thisobject") {
            if let Some(owner) = crate::this_object::resolve_this_object_owner(self.db, &resolver) {
                trace!("resolved {} as ThisObject {{ owner: {:?} }}", name, owner);
                return found(
                    self.db.mk_this_object(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    ),
                    BareNameOrigin::SelfName,
                    all_env,
                );
            }
            if let Some(owner) = crate::this_object::resolve_this_manager_owner(self.db, &resolver)
            {
                trace!("resolved {} as ThisManager {{ owner: {:?} }}", name, owner);
                return found(
                    self.db.mk_this_manager(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    ),
                    BareNameOrigin::SelfName,
                    all_env,
                );
            }
            if let Some((mdo, name)) =
                crate::this_object::resolve_this_record_set_owner(self.db, &resolver)
            {
                if let Some(kind) = hir_def::ty::MetadataKind::record_set_kind_for(mdo) {
                    trace!(
                        "resolved {} as record-set MetadataRef {{ {:?}, {} }}",
                        name.as_str(),
                        kind,
                        name
                    );
                    let ty = self.db.metadata_ref(
                        kind,
                        name.as_str().to_string(),
                        &FixedConfigCtx::ROOT,
                    );
                    return found(ty, BareNameOrigin::SelfName, all_env);
                }
            }
            if let Some((module, availability)) = crate::this_object::resolve_this_common_module(
                self.db,
                &resolver,
                name,
                self.compat_mode,
            ) {
                let effective_env =
                    if self.body_env.is_empty() { self.possible_env } else { self.body_env };
                if effective_env.is_empty() || effective_env.intersects(availability) {
                    self.check_member_env(
                        expr_id,
                        name,
                        availability,
                        EnvMemberKind::GlobalProperty,
                    );
                    return found(
                        self.db.common_module(module.as_str().to_string(), ConfigId::Root),
                        BareNameOrigin::SelfName,
                        availability,
                    );
                }
            }
        }
        // `ЭтаФорма` denotes the form itself just as `ЭтотОбъект` does — the
        // deprecated spelling only earns the `UsingThisForm` hint, not a worse
        // type. The platform's own `ЭтаФорма` entry belongs to the ORDINARY form
        // (`Форма`), so a managed form module finds nothing there and would end
        // up treating the receiver as an unresolved module.
        if self_name_wins && crate::this_object::is_managed_form_module(self.db, &resolver) {
            trace!("resolved {} as managed form Self", name);
            return found(
                self.db.platform_object(crate::form_self::FORM_TYPE_NAME.to_string()),
                BareNameOrigin::SelfName,
                all_env,
            );
        }
        if self_name_wins
            && matches!(name_lower.as_str(), "этотобъект" | "thisobject")
            && resolver.module_id().is_some_and(|module_id| {
                self.db.module_metadata(module_id).module_type
                    == bsl_metadata::ModuleType::CommandModule
            })
        {
            // A command module's `ЭтотОбъект` is a valid notification callback receiver,
            // but it does not expose the current module's methods as object members.
            return found(self.db.unknown(), BareNameOrigin::SelfName, all_env);
        }
        if self_name_wins && crate::this_object::form_module_metadata_missing(self.db, &resolver) {
            return found(self.db.unknown(), BareNameOrigin::SelfName, all_env);
        }

        if usage == BareNameUse::AssignmentTarget && !user_shadows && !body_binding_shadows {
            if !self.in_method_without_form_context()
                && crate::form_self::ordinary_form_surface_owns_name(self.db, &resolver, name)
            {
                return found(self.db.unknown(), BareNameOrigin::FormMember, all_env);
            }
            if let Some(ty) =
                crate::this_object_attr::resolve_this_object_member(self.db, &resolver, name)
            {
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
            if let Some(ty) =
                crate::this_object_attr::resolve_this_record_set_member(self.db, &resolver, name)
            {
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        let flow_local_candidate = bodywide_local
            && !body_binding_shadows
            && !self.assigned_var_names.contains(&flow_key)
            || (scope_sensitive && assigned_in_body)
            || (!scope_sensitive
                && (self.reset_vars.contains(&flow_key) || self.var_types.contains_key(&flow_key)));
        let assignment_receiver_surface_missing = usage == BareNameUse::AssignmentTarget
            && flow_local_candidate
            && self.implicit_self_surface_has_bare_fields()
            && (self.implicit_self_surface_is_missing(MemberSurface::Fields)
                || crate::this_object_attr::standard_member_presence_unknown(
                    self.db, &resolver, name,
                ));
        let flow_origin =
            self.written_name_origin(&resolver, name, user_shadows || body_binding_shadows);
        if !assignment_receiver_surface_missing {
            if bodywide_local
                && !body_binding_shadows
                && !self.assigned_var_names.contains(&flow_key)
            {
                return found(self.db.unknown(), flow_origin, all_env);
            }
            if scope_sensitive {
                if assigned_in_body {
                    let ty = self.flow_local_type_at(name, expr_id);
                    let ty = self.refine_flow_local_type(name, expr_id, ty);
                    return found(ty, flow_origin, all_env);
                }
            } else {
                if self.reset_vars.contains(&flow_key) {
                    return found(self.db.unknown(), flow_origin, all_env);
                }
                if let Some(ty) = self.var_types.get(&flow_key).copied() {
                    let ty = self.refine_flow_local_type(name, expr_id, ty);
                    return found(ty, flow_origin, all_env);
                }
            }
        }

        if user_shadows || body_binding_shadows {
            let ty = self.module_variable_type(name, expr_id);
            return found(ty, BareNameOrigin::UserBinding, all_env);
        }

        // BSL procedures/functions are not first-class values: EDT accepts
        // `СтрДлина(...)` but reports `A = СтрДлина` as an undefined variable.
        if usage == BareNameUse::AssignmentTarget && (resolver_says_builtin || hir_sig.is_some()) {
            return found(self.db.unknown(), BareNameOrigin::Builtin, all_env);
        }

        if !user_shadows && !body_binding_shadows && !self.in_method_without_form_context() {
            if let Some(resolution) =
                crate::form_self::resolve_form_self_property(self.db, &resolver, name)
            {
                trace!("resolved {} as managed-form Self property", name);
                return found(resolution.return_ty, BareNameOrigin::FormMember, all_env);
            }
        }

        if !user_shadows && !body_binding_shadows && !self.in_method_without_form_context() {
            if let Some(ty) = crate::form_attr::resolve_form_attribute(self.db, &resolver, name) {
                trace!("resolved {} as managed-form attribute", name);
                return found(ty, BareNameOrigin::FormMember, all_env);
            }
            if let Some(ty) =
                crate::form_items::resolve_ordinary_form_controls(self.db, &resolver, name)
            {
                trace!("resolved {} as the ordinary form's controls", name);
                return found(ty, BareNameOrigin::FormMember, all_env);
            }
            if crate::form_self::ordinary_form_surface_owns_name(self.db, &resolver, name) {
                trace!("resolved {} on the ordinary form's surface", name);
                return found(self.db.unknown(), BareNameOrigin::FormMember, all_env);
            }
        }

        // Resolve every known implicit member before treating an incomplete surface
        // as a gap. A known form property still owns the target when sibling facts
        // are missing from the platform snapshot.
        if usage == BareNameUse::AssignmentTarget && self.implicit_self_surface_has_bare_fields() {
            if crate::this_object_attr::standard_member_presence_unknown(self.db, &resolver, name) {
                return BareNameResolution::Indeterminate {
                    gaps: vec![BareNameGap::MissingImplicitReceiverSurface],
                };
            }
            // A write to a bare name rests on the receiver's properties.
            let miss = self.bare_name_miss(MemberSurface::Fields);
            if matches!(
                &miss,
                BareNameResolution::Indeterminate { gaps }
                    if gaps.contains(&BareNameGap::MissingImplicitReceiverSurface)
            ) {
                return miss;
            }
        }

        let workspace_owns_common_module = resolver.user_common_module_exists(self.db, name);

        // Implicit `ЭтотОбъект` members (attributes, tabular sections, record-set fields) of the
        // current object/record-set module win over a same-named common module: in that module
        // the bare name denotes the object's own member, not the workspace module. Resolution
        // returns `None` outside an object/record-set module, so a plain common-module name (no
        // colliding member) falls through to the common-module typing below.
        if !user_shadows && !body_binding_shadows {
            if let Some(ty) =
                crate::this_object_attr::resolve_this_object_member(self.db, &resolver, name)
            {
                trace!("resolved {} as implicit ЭтотОбъект.{} member", name, name);
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        if !user_shadows && !body_binding_shadows {
            if let Some(ty) =
                crate::this_object_attr::resolve_this_record_set_member(self.db, &resolver, name)
            {
                trace!("resolved {} as implicit record-set ЭтотОбъект.{} member", name, name);
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        if self.assignment_target_names.contains(&NormName::intern(name.as_str()))
            && self.implicit_local_reaches(expr_id, name)
        {
            return found(self.db.unknown(), BareNameOrigin::FlowLocal, all_env);
        }

        // A bare common-module reference (`ОбщегоНазначения`, used directly) is a value of that
        // module's type, so member calls / hover / completion resolve against its API. Object
        // members above already won; the remaining shadow guard mirrors
        // `dispatch_bare_ident_field_call` (local assignment, declared binding, user
        // method/variable, form attribute / form-self resolved earlier). A module named like a
        // builtin global bailed to Unknown at the builtin check and is resolved by name dispatch.
        if workspace_owns_common_module
            && !user_shadows
            && !body_binding_shadows
            && !assigned_in_body
        {
            if let Some(canonical) = self.canonical_common_module_name(name) {
                trace!("resolved {} as common module type", name);
                return found(
                    self.db.common_module(canonical, ConfigId::Root),
                    BareNameOrigin::CommonModule,
                    all_env,
                );
            }
        }

        // A manager module may qualify one of its own methods with the metadata
        // object's name (`ТестовыйОтчёт.Метод()`). Name dispatch already treats
        // that spelling as this module's object manager; classify the root the
        // same way so it cannot simultaneously become `Absent`.
        if !assigned_in_body {
            if let Some((mdo_type, self_name)) =
                crate::this_object::resolve_this_manager_owner(self.db, &resolver)
            {
                if name.as_str().fold_lower() == self_name.as_str().fold_lower() {
                    return found(
                        self.db.object_manager(
                            mdo_type,
                            self_name.as_str().to_string(),
                            &FixedConfigCtx::ROOT,
                        ),
                        BareNameOrigin::SelfName,
                        all_env,
                    );
                }
            }
        }

        // Everything below denotes a PLATFORM global, so a user symbol holding the
        // name rules them all out. Declared bindings, module variables/methods,
        // form and `ЭтотОбъект` members have already returned above; what remains
        // is an implicit local written earlier in this body and a workspace common
        // module.
        let user_holds_name = workspace_owns_common_module || assigned_in_body;

        // Exported application-context variables are user globals and therefore
        // shadow platform globals, just as exported user methods shadow platform
        // global functions on the call path.
        if !user_holds_name {
            if let Some(export) = self.global_read_export(name) {
                self.check_member_env(
                    expr_id,
                    name,
                    export.availability,
                    EnvMemberKind::GlobalVariable,
                );
                return found(self.db.unknown(), BareNameOrigin::GlobalExport, export.availability);
            }
        }

        // Metadata collections are the exception, and it is not a stylistic one: a
        // collection name is a Global-context PROPERTY, and assigning to it does not
        // declare a local — the platform refuses the write ("property is not
        // writable") — so the name keeps denoting the collection throughout the body.
        // Only a declared owner takes it, and every declared owner has returned
        // above. `manager_collection_shadowed` judges the same way, so this typing
        // and the availability diagnostic stay in agreement.
        if !workspace_owns_common_module {
            if let Some(mdo_type) = bsl_metadata::MdoType::from_plural(name.as_str()) {
                if mdo_type.manager_type_prefix().is_some()
                    || mdo_type == bsl_metadata::MdoType::PaletteColor
                {
                    trace!("resolved {} as manager collection {:?}", name, mdo_type);
                    self.check_manager_collection_env(expr_id, name, mdo_type);
                    let availability =
                        crate::platform_global_lookup::manager_collection_env(mdo_type);
                    return found(
                        self.db.manager_collection(mdo_type),
                        BareNameOrigin::ManagerCollection,
                        availability,
                    );
                }
            }
        }

        if !user_holds_name {
            if let Some((id, env)) =
                crate::platform_global_lookup::resolve_platform_global_property(self.db, name)
            {
                trace!("resolved {} as platform global → {:?}", name, id);
                self.check_member_env(expr_id, name, env, EnvMemberKind::GlobalProperty);
                self.check_min_platform(expr_id, name, || {
                    crate::min_platform::global_property(name.as_str())
                });
                self.check_compat_mode(expr_id, name, || {
                    crate::compat_mode::hidden_global(name.as_str())
                });
                return found(id, BareNameOrigin::PlatformProperty, env);
            }
        }

        if !user_holds_name {
            if let Some(symbol) =
                bsl_platform::PlatformGlobalCatalog::instance().lookup(name.as_str())
            {
                if symbol.kind == bsl_platform::PlatformGlobalKind::Property
                    && symbol.capabilities.readable_as_value == Some(true)
                {
                    let availability = hir_def::execution_env::EnvFlags::from_platform_context(
                        symbol.context.as_ref(),
                    );
                    self.check_member_env(
                        expr_id,
                        name,
                        availability,
                        EnvMemberKind::GlobalProperty,
                    );
                    self.check_min_platform(expr_id, name, || {
                        crate::min_platform::global_property(name.as_str())
                    });
                    self.check_compat_mode(expr_id, name, || {
                        crate::compat_mode::hidden_global(name.as_str())
                    });
                    return found(
                        self.db.unknown(),
                        BareNameOrigin::PlatformProperty,
                        availability,
                    );
                }
            }
        }

        if !user_holds_name {
            if let Some(id) =
                crate::platform_global_lookup::resolve_platform_system_enum_type(self.db, name)
            {
                trace!("resolved {} as platform system enum → {:?}", name, id);
                let availability = bsl_platform::PlatformGlobalCatalog::instance()
                    .lookup(name.as_str())
                    .map_or(all_env, |symbol| {
                        hir_def::execution_env::EnvFlags::from_platform_context(
                            symbol.context.as_ref(),
                        )
                    });
                self.check_member_env(expr_id, name, availability, EnvMemberKind::Type);
                self.check_min_platform(expr_id, name, || {
                    crate::min_platform::platform_type(name.as_str())
                });
                return found(id, BareNameOrigin::PlatformSystemEnum, availability);
            }
        }

        if resolved.is_some() && !resolver_says_builtin {
            return found(self.db.unknown(), BareNameOrigin::UserBinding, all_env);
        }

        // A conditionally declared standard attribute whose presence this object's own
        // properties refute (`ЭтоГруппа` of a non-hierarchical catalog, `Код` of a
        // zero-length code) is a proven absence: the configuration metadata decides it,
        // so no platform member-surface attestation is needed. The same holds for a field
        // the effective object has and the extension does not borrow: its absence from the
        // lexical surface is stated by the configuration, not by a possibly incomplete
        // platform snapshot. Only a plain value read is owned here: a bare call keeps the
        // call channel's conservative silence, and the unknown-name miss below stays gated
        // on that attestation.
        if usage == BareNameUse::ReadValue
            && !self.reading_bare_call_callee
            && (crate::this_object_attr::standard_member_known_absent(self.db, &resolver, name)
                || crate::this_object_attr::this_object_member_known_unborrowed(
                    self.db, &resolver, name,
                ))
        {
            return BareNameResolution::Absent;
        }

        // The callee of a bare call is read as a value before the call channel runs, but
        // the verdict about it rests on the receiver's methods; `reading_bare_call_callee`
        // is set exactly while that callee path is inferred, and an assignment target is
        // never one.
        let surface = if usage == BareNameUse::ReadValue && self.reading_bare_call_callee {
            MemberSurface::Methods
        } else {
            MemberSurface::Fields
        };
        if surface == MemberSurface::Fields
            && crate::this_object_attr::standard_member_presence_unknown(self.db, &resolver, name)
        {
            return BareNameResolution::Indeterminate {
                gaps: vec![BareNameGap::MissingImplicitReceiverSurface],
            };
        }
        self.bare_name_miss(surface)
    }

    /// What a miss of every owner amounts to: `Absent` only when the user global
    /// surface, configuration root, platform catalog and the implicit receiver's
    /// `surface` (the one the miss rests on: methods for a call, properties for a
    /// read or write) are complete.
    pub(super) fn bare_name_miss(&mut self, surface: MemberSurface) -> BareNameResolution {
        // Building the cached maps also records whether every user-global body
        // (global common + application modules) was readable and enumerable.
        self.global_export_map();
        let mut gaps = Vec::new();
        if self.global_surface_incomplete {
            gaps.push(BareNameGap::UnreadUserGlobalSurface);
        }
        if !self.db.workspace_load_complete()
            || !self.db.file_has_visible_config(self.context_file_id)
        {
            gaps.push(BareNameGap::MissingConfigurationRoot);
        }
        if self.implicit_self_surface_is_missing(surface) {
            gaps.push(BareNameGap::MissingImplicitReceiverSurface);
        }

        let target = self.db.target_platform_version();
        let platform_status =
            bsl_platform::PlatformGlobalCatalog::instance().status_for_target(target.as_deref());
        classify_bare_name_miss(gaps, platform_status)
    }

    /// Whether the implicit receiver's `surface` is a gap, so a bare name no owner
    /// claimed cannot be called absent.
    ///
    /// ONE surface is asked, the one the verdict rests on: a bare CALL rests on the
    /// receiver's methods, a bare READ (and a write to a bare name) on its fields. Asking
    /// for both would close the gate for every type that can only ever be attested for
    /// one of them - a form is extended by the configuration, so its properties are open
    /// and its attestation covers the methods alone (`OVERLAYS.md`) - however complete
    /// the attested surface is.
    pub(super) fn implicit_self_surface_is_missing(&self, surface: MemberSurface) -> bool {
        let receiver_surface = self.implicit_self_surface();
        let data = bsl_platform::PlatformData::instance();
        match receiver_surface {
            ImplicitSelfSurface::PlatformTypes(type_names) => {
                // A borrowed managed form (`<BaseForm>`) needs both its merged base
                // dialog (for inherited main-attribute extensions) and a readable paired
                // base module (for base-module procedures) before a missing bare call or
                // name can be proved absent.
                let base_form_incomplete = self.get_resolver().module_id().is_some_and(|id| {
                    self.db.module_metadata(id).form.as_deref().is_some_and(|form| {
                        if !form.has_base_form() {
                            return false;
                        }
                        if !form.base_form_merged() {
                            return true;
                        }
                        match (self.weaving_base, self.effective_extension) {
                            (Some(base_module), _) => self.db.file_is_unread(base_module.file_id),
                            // Effective inference only runs once the base module was read and spliced.
                            (None, Some(_)) => false,
                            (None, None) => true,
                        }
                    })
                });
                if base_form_incomplete {
                    return true;
                }
                // A missing candidate may still own the name even if another type is known.
                // Present type records are not enough: the corpus must also attest that
                // their member lists are complete before a missing bare member is absent.
                !platform_types_surface_attested(data, &type_names, surface)
            }
            ImplicitSelfSurface::Receiver(receiver_ty) => {
                // Manager modules have no bare implicit context fields (`module_implicit.rs`,
                // `implicit_self_surface_has_bare_fields`), so a bare value read never depends
                // on the manager's property surface.
                if surface == MemberSurface::Fields
                    && matches!(self.db.lookup_type(receiver_ty), TypeKind::ThisManager { .. })
                {
                    return false;
                }
                let platform_missing =
                    match implicit_receiver_platform_type_name(self.db, receiver_ty) {
                        Some(type_name) => {
                            !platform_member_surface_is_complete(data, &type_name, surface)
                        }
                        None => true,
                    };
                if platform_missing {
                    return true;
                }
                if surface == MemberSurface::Fields {
                    let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                        self.db,
                        self.context_file_id,
                    );
                    if crate::field_enum::metadata_fields_open(self.db, &obj_resolver, receiver_ty)
                    {
                        return true;
                    }
                }
                false
            }
            ImplicitSelfSurface::OrdinaryForm { types, owner } => {
                let form_surface_missing = !platform_types_surface_attested(data, &types, surface);
                let owner_surface_missing = match object_platform_type_name(owner.0) {
                    Some(type_name) => {
                        !platform_member_surface_is_complete(data, type_name, surface)
                    }
                    None => true,
                };
                let owner_fields_open = surface == MemberSurface::Fields && {
                    let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                        self.db,
                        self.context_file_id,
                    );
                    let owner_ty = self.db.mk_this_object(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    );
                    crate::field_enum::metadata_fields_open(self.db, &obj_resolver, owner_ty)
                };
                let owner_module_unread =
                    self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1);
                form_surface_missing
                    || owner_surface_missing
                    || owner_fields_open
                    || owner_module_unread
            }
            ImplicitSelfSurface::OrdinaryFormRead { types, main } => {
                // The variant is built for value reads: its list and register mains are
                // fields-only surfaces. A bare call of this receiver is still judged
                // (its callee verdict is computed, then silenced by
                // `implicit_receiver_call_is_silent`), so the asked surface is passed
                // through rather than pinned to `Fields`: an unattested method surface
                // then reads as a gap, the safe direction, instead of being waved
                // through on a fields attestation that says nothing about methods.
                let form_surface_missing = !platform_types_surface_attested(data, &types, surface);
                let main_surface_missing = match main {
                    crate::form_self::OrdinaryFormReadMain::List { english_head } => {
                        !platform_member_surface_is_complete(data, english_head, surface)
                    }
                    crate::form_self::OrdinaryFormReadMain::Register { kind, name } => {
                        let platform_missing =
                            match kind.platform_prefix().or_else(|| kind.bare_platform_type()) {
                                Some(type_name) => {
                                    !platform_member_surface_is_complete(data, type_name, surface)
                                }
                                None => true,
                            };
                        let register_fields_open = surface == MemberSurface::Fields && {
                            let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                                self.db,
                                self.context_file_id,
                            );
                            let receiver = self.db.metadata_ref(
                                kind,
                                name.as_str().to_string(),
                                &FixedConfigCtx::ROOT,
                            );
                            crate::field_enum::metadata_fields_open(
                                self.db,
                                &obj_resolver,
                                receiver,
                            )
                        };
                        let record_set_module_gap = kind
                            != hir_def::ty::MetadataKind::InformationRegisterRecordManager
                            && crate::field_enum::register_parent_for_kind(kind).is_some_and(
                                |mdo_type| {
                                    self.get_resolver()
                                        .record_set_module_has_unread_or_exported_var(
                                            self.db, mdo_type, &name,
                                        )
                                },
                            );
                        platform_missing || register_fields_open || record_set_module_gap
                    }
                    crate::form_self::OrdinaryFormReadMain::OwnOnly { main_surface_complete } => {
                        !main_surface_complete
                    }
                };
                form_surface_missing || main_surface_missing
            }
            ImplicitSelfSurface::Unreadable => true,
            ImplicitSelfSurface::None => false,
        }
    }
}
