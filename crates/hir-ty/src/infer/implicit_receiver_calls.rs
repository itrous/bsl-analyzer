use super::*;

impl<'db> InferenceContext<'db> {
    /// A bare call whose name is both a method of this module's implicit receiver
    /// and a platform global function. The platform binds it to the receiver:
    /// `ПолучитьФорму()` in an object module and `ПолучитьДанныеВыбора(Параметры)`
    /// in a manager module compile although the same-named globals require one and
    /// two arguments, and four arguments to `ПолучитьФорму` in an object module fail
    /// at the fourth ("Слишком много фактических параметров"), where the global
    /// accepts six (8.3.17 and 8.3.27). So the call is judged by the receiver's
    /// signature, exactly as the qualified `ЭтотОбъект.<Имя>(...)`.
    ///
    /// One documented exception: `ПолучитьДанныеВыбора` with two arguments in a
    /// manager module calls the global function (the manager method's help says
    /// so, and the probe returned the data of the type passed first).
    ///
    /// Only the `Receiver` surface. A value manager has no method that shares a name
    /// with a global function; a form's (`ПодключитьОбработчикОжидания`,
    /// `ОтключитьОбработчикОжидания`) take the global's parameters, so the global
    /// signature judges them alike. `None` leaves the call to the cascade.
    pub(super) fn resolve_bare_receiver_call_over_global(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        let info = self.bare_receiver_global_method(name, args.len())?;
        for arg in args {
            self.infer_expr(*arg);
        }
        // No availability verdict here: the platform compiles a thick-client-only
        // receiver method (`ПолучитьФорму` of an ordinary-application object) in the
        // server context of the same module without complaint, so the method's
        // availability says nothing about whether this module compiles.
        let return_ty = self.record_candidate_call_arg_binding(callee, args, info.candidates);
        self.expr_types.insert(callee, self.db.unknown());
        Some(return_ty)
    }

    fn bare_receiver_global_method(
        &self,
        name: &Name,
        argument_count: usize,
    ) -> Option<crate::method_lookup::MethodInfo> {
        if name.is_missing() || self.bare_module_method_exists(name) {
            return None;
        }
        if !platform_global_is_callable(name) {
            return None;
        }
        if argument_count == 2
            && crate::method_lookup::is_platform_name_str(
                name.as_str(),
                "ПолучитьДанныеВыбора",
                "GetChoiceData",
            )
        {
            return None;
        }
        let ImplicitSelfSurface::Receiver(receiver_ty) = self.implicit_self_surface() else {
            return None;
        };
        crate::method_lookup::lookup_method_with_refinement(self.db, receiver_ty, name, None)
    }

    /// Whether the module's implicit receiver surface prevents proving that a bare call
    /// targets a platform global function (because the receiver surface is unreadable or
    /// its owner object module body was unread).
    pub(crate) fn implicit_self_surface_blocks_global_call_proof(&self) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::None
            | ImplicitSelfSurface::Receiver(_)
            | ImplicitSelfSurface::PlatformTypes(_) => false,
            ImplicitSelfSurface::OrdinaryForm { owner, .. } => {
                self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1)
            }
            ImplicitSelfSurface::Unreadable | ImplicitSelfSurface::OrdinaryFormRead { .. } => true,
        }
    }

    /// Whether the implicit receiver owns a method named `name` that shadows a bare
    /// platform global call.
    pub(crate) fn bare_receiver_shadows_global_call(
        &self,
        name: &Name,
        argument_count: usize,
    ) -> bool {
        if self.bare_receiver_global_method(name, argument_count).is_some() {
            return true;
        }
        matches!(
            self.implicit_self_surface(),
            ImplicitSelfSurface::OrdinaryForm { .. } | ImplicitSelfSurface::OrdinaryFormRead { .. }
        ) && self.implicit_receiver_owns_method(name)
    }

    /// Whether a variable answers `name` as a value: a parameter or `Перем` of the
    /// body, an implicit local written in it, a module-level `Перем`, or an export
    /// variable of an application module.
    pub(super) fn variable_holds_name(&mut self, name: &hir_def::Name) -> bool {
        self.body_declares_binding(name)
            || self.assigned_var_names.contains(&NormName::intern(name.as_str()))
            || self.get_resolver().resolve_module_variable(self.db, name).is_some()
            || self.global_read_export(name).is_some()
    }

    /// The last stop of the bare-call cascade: `Имя(...)` that no method of this
    /// module, no method of its implicit receiver, no export of a global common or
    /// application module and no platform global owns. BSL refuses to compile the
    /// WHOLE module around such a call, so silence here costs far more than a
    /// squiggle — but only a proven absence earns the verdict.
    ///
    /// Certainty is not decided a second time: `verdict` is the callee's own
    /// bare-name verdict (`classify_bare_name_miss`, recorded by
    /// [`Self::infer_path_name`] while this very call inferred the callee expression),
    /// or, when a variable answered that value read, the same miss classification
    /// asked directly ([`Self::bare_name_miss`]). A miss under ANY [`BareNameGap`] — an
    /// unread user global surface, a missing configuration root, a platform catalog
    /// that is Missing / Unverified / UnsupportedTarget — is `Indeterminate` and says
    /// nothing.
    ///
    /// The bare-name cascade knows nothing about the IMPLICIT receiver, and in an
    /// object, record-set or manager module that receiver owns a whole platform
    /// surface: `ЭтоНовый()`, `Записать()` in an object module, `Загрузить()` in a
    /// record-set module, `ПолучитьМакет()` in a report's object module, `Закрыть()`
    /// in a managed form module are all `ЭтотОбъект.<метод>()` written without the
    /// receiver. So it is cleared here, through the platform catalog the qualified
    /// spelling is judged by, and where the receiver exists but cannot be built the
    /// call keeps its silence. The callee's value read asks the same silence
    /// ([`Self::implicit_receiver_call_is_silent`]) before emitting `UnresolvedName`,
    /// so the two channels agree on the call and still disagree on a value read
    /// of that spelling.
    pub(super) fn report_absent_bare_call(
        &mut self,
        name: &hir_def::Name,
        callee: ExprId,
        verdict: BareNameVerdict,
    ) {
        if name.is_missing() || verdict != BareNameVerdict::Absent {
            return;
        }
        if is_undocumented_platform_global(name.as_str()) || self.module_compiles_nowhere() {
            return;
        }
        // The platform compiles a module per environment and drops the branches that
        // environment rules out, so a call no environment of this body compiles cannot
        // fail the module — `#Если Клиент` inside a server-only form procedure is the
        // common shape.
        if self.in_uncompiled_branch {
            return;
        }
        // Shared with the callee's value read: a recognised method, or a
        // receiver whose surface cannot be produced. `Unreadable` is silence
        // without recognition — absence is not proven — and both channels must
        // share it, or `UnresolvedName` accuses a token this channel leaves alone.
        if self.implicit_receiver_call_is_silent(name) {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedBareCall {
            expr: callee,
            name: name.clone(),
        });
    }

    /// Infer the callee of a bare call. A path callee is marked so the value
    /// read does not emit `UnresolvedName` for a callee the call channel
    /// leaves undiagnosed; a nested read inside any other callee shape is not
    /// that callee and keeps the ordinary value diagnostic.
    pub(super) fn infer_bare_call_callee(&mut self, callee: ExprId) -> TypeId {
        let is_path = matches!(self.body.expr(callee), Expr::Path(_));
        let previous = self.reading_bare_call_callee;
        if is_path {
            self.reading_bare_call_callee = true;
        }
        let ty = self.infer_expr(callee);
        self.reading_bare_call_callee = previous;
        ty
    }

    /// Whether a bare call of `name` is left undiagnosed because of this
    /// module's implicit receiver: the receiver owns the method, or it exists
    /// but its surface cannot be produced. `Unreadable` is not recognition;
    /// it is still silence, because absence is not proven.
    pub(super) fn implicit_receiver_call_is_silent(&self, name: &hir_def::Name) -> bool {
        matches!(
            self.implicit_self_surface(),
            ImplicitSelfSurface::Unreadable | ImplicitSelfSurface::OrdinaryFormRead { .. }
        ) || self.implicit_receiver_owns_method(name)
    }

    /// Whether the call channel already recognises `name` as a method of this
    /// module's implicit receiver. `Unreadable` is not recognition: the
    /// surface cannot be produced, so this answers `false`.
    pub(super) fn implicit_receiver_owns_method(&self, name: &hir_def::Name) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::Receiver(receiver_ty) => {
                crate::method_lookup::lookup_method_with_refinement(
                    self.db,
                    receiver_ty,
                    name,
                    None,
                )
                .is_some()
            }
            ImplicitSelfSurface::PlatformTypes(type_names) => {
                let data = bsl_platform::PlatformData::instance();
                type_names.iter().any(|ty| data.get_method(ty, name.as_str()).is_some())
            }
            ImplicitSelfSurface::OrdinaryForm { types, owner } => {
                let data = bsl_platform::PlatformData::instance();
                types.iter().any(|ty| data.get_method(ty, name.as_str()).is_some())
                    || self.form_owner_owns_method(owner.0, &owner.1, name)
            }
            ImplicitSelfSurface::OrdinaryFormRead { types, main } => {
                self.ordinary_form_read_owns_method(&types, &main, name)
            }
            ImplicitSelfSurface::None | ImplicitSelfSurface::Unreadable => false,
        }
    }

    /// Whether the object an ordinary form belongs to provides `name` to the form's
    /// module: a method of the object's platform type, or an export the object module
    /// declares. An unread object module is not recognition and answers `false`; silence
    /// for absent-call verdicts comes from `implicit_self_surface_is_missing`.
    fn form_owner_owns_method(
        &self,
        mdo_type: bsl_metadata::MdoType,
        owner_name: &Name,
        name: &Name,
    ) -> bool {
        let receiver = self.db.mk_this_object(
            ConfigId::Root,
            MdoRefFacet::new(mdo_type, owner_name.as_str().to_string()),
        );
        if crate::method_lookup::lookup_method_with_refinement(self.db, receiver, name, None)
            .is_some()
        {
            return true;
        }
        match self.get_resolver().resolve_object_module_method(self.db, mdo_type, owner_name, name)
        {
            Ok(method) => {
                self.has_reachable_export(method.method_id.module, name).unwrap_or(method.is_export)
            }
            Err(_) => false,
        }
    }

    /// See [`hir_def::ModuleMetadata::compiles_nowhere`].
    pub(super) fn module_compiles_nowhere(&self) -> bool {
        let Some(module_id) = self.get_resolver().module_id() else {
            return false;
        };
        self.db.module_metadata(module_id).compiles_nowhere()
    }

    pub(super) fn implicit_self_surface_has_bare_fields(&self) -> bool {
        use bsl_metadata::ModuleType;

        let module_type = self
            .get_resolver()
            .module_id()
            .map(|module_id| self.db.module_metadata(module_id).module_type);
        match (self.implicit_self_surface(), module_type) {
            (ImplicitSelfSurface::None, _) | (_, Some(ModuleType::Unknown)) | (_, None) => false,
            (ImplicitSelfSurface::Receiver(_), Some(ModuleType::ManagerModule)) => false,
            (ImplicitSelfSurface::Unreadable, Some(ModuleType::ManagerModule)) => false,
            (ImplicitSelfSurface::Receiver(_) | ImplicitSelfSurface::Unreadable, Some(_))
            | (
                ImplicitSelfSurface::PlatformTypes(_)
                | ImplicitSelfSurface::OrdinaryForm { .. }
                | ImplicitSelfSurface::OrdinaryFormRead { .. },
                Some(_),
            ) => true,
        }
    }

    /// What a bare name in this module implicitly hangs off — the value `ЭтотОбъект`
    /// denotes here.
    ///
    /// The match is on the module TYPE and therefore exhaustive on purpose: a new
    /// module kind must be classified deliberately, because getting it wrong in the
    /// `None` direction accuses correct code.
    ///
    /// `Unreadable` is the honest answer wherever a receiver exists but its surface
    /// cannot be produced: an ordinary form whose sidecar was not read (absent, stale,
    /// or rejected), or a form whose `Form.xml` failed to load. An ordinary form with a
    /// typed object main attribute uses `OrdinaryForm` (form types plus the main
    /// attribute's object and module exports); other ordinary forms with a read sidecar
    /// use `OrdinaryFormRead` (list, register, or `OwnOnly`).
    /// A managed form module sees no object module at all — the object lives on the
    /// server behind `РеквизитФормыВЗначение` — so its receiver is the form and the
    /// extension its main attribute mixes in, and nothing more.
    pub(super) fn implicit_self_surface(&self) -> ImplicitSelfSurface {
        use bsl_metadata::ModuleType;

        let resolver = self.get_resolver();
        let Some(module_id) = resolver.module_id() else {
            return ImplicitSelfSurface::Unreadable;
        };
        let metadata = self.db.module_metadata(module_id);
        match metadata.module_type {
            ModuleType::CommonModule
            | ModuleType::ApplicationModule
            | ModuleType::ManagedApplicationModule
            | ModuleType::OrdinaryApplicationModule
            | ModuleType::SessionModule
            | ModuleType::ExternalConnectionModule
            | ModuleType::CommandModule
            | ModuleType::HTTPServiceModule
            | ModuleType::WebServiceModule
            | ModuleType::IntegrationServiceModule => ImplicitSelfSurface::None,

            ModuleType::ObjectModule => {
                match crate::this_object::resolve_this_object_owner(self.db, &resolver) {
                    Some((mdo_type, name)) => {
                        ImplicitSelfSurface::Receiver(self.db.mk_this_object(
                            ConfigId::Root,
                            MdoRefFacet::new(mdo_type, name.as_str().to_string()),
                        ))
                    }
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::ManagerModule => {
                match crate::this_object::resolve_this_manager_owner(self.db, &resolver) {
                    Some((mdo_type, name)) => {
                        ImplicitSelfSurface::Receiver(self.db.mk_this_manager(
                            ConfigId::Root,
                            MdoRefFacet::new(mdo_type, name.as_str().to_string()),
                        ))
                    }
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::RecordSetModule => {
                match crate::this_object::resolve_this_record_set_owner(self.db, &resolver)
                    .and_then(|(mdo_type, name)| {
                        Some((hir_def::ty::MetadataKind::record_set_kind_for(mdo_type)?, name))
                    }) {
                    Some((kind, name)) => ImplicitSelfSurface::Receiver(self.db.metadata_ref(
                        kind,
                        name.as_str().to_string(),
                        &FixedConfigCtx::ROOT,
                    )),
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::FormModule => match metadata.form.as_deref() {
                Some(form) if form.is_managed() => ImplicitSelfSurface::PlatformTypes(
                    crate::form_self::managed_form_self_types(form),
                ),
                // Without a read sidecar (absent, stale, rejected) nothing is known: no guess.
                Some(form) if form.is_ordinary() => {
                    if let Some(owner) = crate::form_self::ordinary_form_owner(form) {
                        ImplicitSelfSurface::OrdinaryForm {
                            types: crate::form_self::ordinary_form_self_types(),
                            owner,
                        }
                    } else if let Some(main) = crate::form_self::ordinary_form_read_main(form) {
                        ordinary_read_surface(main)
                    } else {
                        ImplicitSelfSurface::Unreadable
                    }
                }
                _ => ImplicitSelfSurface::Unreadable,
            },

            // Only a constant owns a value-manager module; its receiver is
            // `КонстантаМенеджерЗначения.<Имя>`.
            ModuleType::ValueManagerModule => {
                match crate::this_object::resolve_this_value_manager_owner(self.db, &resolver) {
                    Some(name) => ImplicitSelfSurface::Receiver(self.db.metadata_ref(
                        hir_def::ty::MetadataKind::ConstantValueManager,
                        name.as_str().to_string(),
                        &FixedConfigCtx::ROOT,
                    )),
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::Unknown => ImplicitSelfSurface::Unreadable,
        }
    }

    /// Resolves a call against the methods of the module being inferred, judges it
    /// against the caller's compilation directive and binds its arguments.
    ///
    /// `None` means the module declares no such method — what that means is the
    /// caller's decision: a bare name may still be a global function or a common
    /// module export, while a self-qualified receiver has no surface left.
    pub(super) fn infer_local_method_call(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        let methods = self.find_reachable_local_methods(name);
        let method = methods.first().cloned().or_else(|| self.find_local_method(name))?;
        Some(self.finish_local_method_call(method, &methods, args, callee, true))
    }

    /// `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` reaching this form module's own
    /// method: judged exactly as the equivalent bare call, plus the export rule —
    /// only exported methods are members of the form value. A non-exported one
    /// compiles, but 8.3.17 and 8.3.27 both fail the call at run time with «Метод
    /// объекта не обнаружен (Имя)», on the client and on the server alike. The call
    /// still resolves to the declaration, so navigation and argument checks keep
    /// working. `None` means the module declares no such method; whether that is a
    /// miss is the caller's decision.
    pub(super) fn infer_form_self_call(
        &mut self,
        self_name: &hir_def::Name,
        method_name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        if self.find_local_method(method_name).is_some_and(|m| !m.is_export) {
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: callee,
                receiver_name: self_name.clone(),
                method_name: method_name.clone(),
                kind: UnresolvedMethodKind::SelfMethodNotExport,
            });
        }
        self.infer_local_method_call(method_name, args, callee)
    }

    /// The declaration a call to `name` from this module's own code reaches.
    pub(super) fn find_local_method(
        &self,
        name: &hir_def::Name,
    ) -> Option<Arc<hir_def::module_interface::MethodDecl>> {
        // Weaving: a `&Вместо`/`&Перед`/`&После` interceptor calling a base
        // sibling that the extension does not define falls back to the paired
        // base module's declarations (the extension shadows the base).
        match &self.local_symbols {
            Some(symbols) => {
                symbols.find_method_shared(NormName::intern(name.as_str())).cloned().or_else(|| {
                    self.effective_extension
                        .and_then(|ext| self.db.interface_method_named(ext, name))
                })
            }
            None => {
                let module_id = hir_def::ModuleId::new(self.context_file_id);
                self.db.interface_method_named(module_id, name)
            }
        }
        .or_else(|| self.weaving_base.and_then(|base| self.db.interface_method_named(base, name)))
    }

    /// An ordinary symbol with a self name's spelling shadows the predefined
    /// meaning: a parameter, a `Перем` in a compatible compile environment,
    /// an assignment target, or a user method. Typing such a receiver as the
    /// module's own object or form would invent members it does not have.
    pub(super) fn self_name_is_shadowed(
        &self,
        name: &hir_def::Name,
        resolver: &Resolver,
        body_owner_shadows: bool,
    ) -> bool {
        body_owner_shadows
            || matches!(
                resolver.resolve_name(self.db, name),
                Some(
                    hir_def::resolver::Resolution::Method(_)
                        | hir_def::resolver::Resolution::Variable(_)
                )
            )
    }

    /// Whether a form attribute, ordinary-form surface member, or member of `ЭтотОбъект` owns
    /// `name`, shadowing any same-named common module or global on a bare receiver.
    pub(super) fn implicit_self_surface_owns_name(
        &self,
        resolver: &hir_def::resolver::Resolver,
        name: &Name,
    ) -> bool {
        crate::form_attr::resolve_form_attribute(self.db, resolver, name).is_some()
            || crate::form_self::ordinary_form_surface_owns_name(self.db, resolver, name)
            || crate::this_object_attr::resolve_this_object_member(self.db, resolver, name)
                .is_some()
            || crate::this_object_attr::resolve_this_record_set_member(self.db, resolver, name)
                .is_some()
    }
}
