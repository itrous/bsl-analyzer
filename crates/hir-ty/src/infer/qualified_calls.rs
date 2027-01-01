use super::*;

impl<'db> InferenceContext<'db> {
    /// `static_receiver` — the call names the module directly
    /// (`Модуль.Метод()`), as opposed to a variable holding a module value
    /// (`М = ОбщегоНазначения.ОбщийМодуль(...); М.Метод()`). Flow-insensitive
    /// typing keeps only the LAST module assigned to such a variable, so
    /// accessibility verdicts against it would misfire on the common
    /// per-`#Если`-branch module selection idiom.
    pub(super) fn infer_qualified_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        call_expr: ExprId,
        static_receiver: bool,
        suppress_unresolved: bool,
    ) -> TypeId {
        for arg in args {
            self.infer_expr(*arg);
        }

        let resolver = self.get_resolver();

        match method_resolution::resolve_qualified_call(
            self.db,
            module_name,
            method_name,
            &resolver,
        ) {
            Ok(resolution) => {
                if !resolution.is_export && !suppress_unresolved {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                        expr: call_expr,
                        receiver_name: module_name.clone(),
                        method_name: method_name.clone(),
                        kind: UnresolvedMethodKind::MethodNotExport,
                    });
                }

                if static_receiver && resolution.is_export {
                    self.check_common_module_callee_env(
                        call_expr,
                        Some(module_name),
                        resolution.method_id.module,
                    );
                }

                // `ОбщегоНазначения.ОбщийМодуль("Имя")` (in English
                // `Common.CommonModule("Name")` / `CommonUse.CommonModule("Name")`)
                // returns the named common module as a value. Its own inferred return is
                // uninformative — `Unknown` from `Вычислить`,
                // or `Undefined` because the real БСП body has an `Иначе Модуль = Неопределено`
                // arm that wins under flow-insensitive typing. Narrowing on either gives the
                // receiver a `CommonModule` type for member resolution / hover / completion,
                // without overriding a method that declares a genuinely useful return type.
                let mut return_ty =
                    self.documented_return(resolution.method_id, resolution.return_type);
                let uninformative_return = self.is_unknown(return_ty)
                    || (self.is_undefined(return_ty)
                        && !method_resolution::has_explicit_documented_return(
                            self.db,
                            resolution.method_id,
                        ));
                let mut named_by_argument = false;
                if uninformative_return
                    && !self.body.is_torn_expression(call_expr)
                    && !args.iter().any(|&arg| self.body.is_torn_expression(arg))
                    && hir_def::common_module_ref::is_common_module_accessor_call(
                        module_name,
                        method_name,
                    )
                {
                    if let Some(ty) = self.common_module_type_from_args(args) {
                        return_ty = ty;
                        named_by_argument = true;
                    }
                }
                // A module named by its argument is a known value, whatever the accessor's body
                // returns on its other paths.
                if !named_by_argument {
                    self.user_call_targets.insert(call_expr, vec![resolution.method_id]);
                }
                let Ok(candidates) = crate::user_call_candidates::for_resolved_method(
                    self.db,
                    resolution.method_id,
                    return_ty,
                ) else {
                    return self.db.unknown();
                };
                self.record_candidate_call_arg_binding(call_expr, args, candidates)
            }
            Err(kind) => {
                if matches!(kind, UnresolvedMethodKind::MethodNotFound) {
                    let source_root_id = self
                        .db
                        .file_source_root_input(self.context_file_id)
                        .source_root_id(self.db);
                    let module_in_workspace = self
                        .db
                        .module_index(source_root_id)
                        .resolve_common_module(module_name)
                        .is_some();

                    if !module_in_workspace {
                        if let crate::platform_global_lookup::PlatformGlobalLookup::Resolved {
                            ty: return_ty,
                            env,
                        } = crate::platform_global_lookup::try_resolve_platform_global_member(
                            self.db,
                            module_name,
                            method_name,
                        ) {
                            self.check_member_env(
                                call_expr,
                                method_name,
                                env,
                                EnvMemberKind::Method,
                            );
                            self.check_min_platform(call_expr, method_name, || {
                                crate::min_platform::global_member(
                                    module_name.as_str(),
                                    method_name.as_str(),
                                )
                            });
                            self.expr_types.insert(call_expr, self.db.unknown());
                            return return_ty;
                        }
                    }
                }

                // `BodyUnread` travels on: inference records the outcome it actually
                // reached, and whether an outcome is worth telling the user about is
                // the diagnostics layer's call, not this one's.
                if !suppress_unresolved {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                        expr: call_expr,
                        receiver_name: module_name.clone(),
                        method_name: method_name.clone(),
                        kind,
                    });
                }

                self.db.unknown()
            }
        }
    }

    /// Type of `ОбщийМодуль("Имя")` when the single argument is a plain (non-dotted) string
    /// literal naming a known common module: `Some(CommonModule{canonical_name})`. The dotted
    /// form (`"Справочники.Имя"`, a manager) and unknown names return `None`.
    fn common_module_type_from_args(&self, args: &[ExprId]) -> Option<TypeId> {
        let [arg] = args else {
            return None;
        };
        let Expr::Literal(Literal::String(literal)) = self.body.expr(*arg) else {
            return None;
        };
        if literal.contains('.') {
            return None;
        }
        let name = Name::new(literal);
        // Only narrow to a module visible from this file's configuration — the same guard the
        // resolver applies, so the type and later member resolution agree on one module rather
        // than typing against a source-root sibling hidden in the current config.
        if !self.get_resolver().user_common_module_exists(self.db, &name) {
            return None;
        }
        let canonical = self.canonical_common_module_name(&name)?;
        Some(self.db.common_module(canonical, ConfigId::Root))
    }

    /// The declared spelling of the common module `name`. A module declared without
    /// `Module.bsl` is absent from the path index; its declaration still carries it.
    pub(super) fn canonical_common_module_name(&self, name: &Name) -> Option<String> {
        let source_root_id =
            self.db.file_source_root_input(self.context_file_id).source_root_id(self.db);
        self.db
            .module_index(source_root_id)
            .canonical_common_module_name(name)
            .map(str::to_string)
            .or_else(|| {
                self.db
                    .resolve_common_module(self.context_file_id, name.as_str())
                    .map(|cm| bsl_metadata::MdObject::name(cm.as_ref()).to_string())
            })
    }

    pub(super) fn dispatch_bare_ident_field_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        root_expr: ExprId,
        call_expr: ExprId,
    ) -> BareReceiverDispatch {
        use hir_def::resolver::Resolution;

        let resolver = self.get_resolver();

        match resolver.resolve_name(self.db, module_name) {
            Some(Resolution::Local(_) | Resolution::Variable(_) | Resolution::Method(_)) => {
                return BareReceiverDispatch::Unhandled;
            }
            Some(Resolution::Builtin(_)) | None => {}
        }

        if self
            .body_owns_bare_name_at(module_name, root_expr, BareNameUse::ReadValue)
            .assigned_in_body
        {
            return BareReceiverDispatch::Unhandled;
        }

        // `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` in a form module whose form metadata is
        // not a readable managed form (binary `Form.bin`, or no form metadata at all) is a
        // self-reference to the module, not a module named `ЭтотОбъект`/`ЭтаФорма`. A user
        // method of this module is judged as in a managed form; any other name is a platform
        // form member we cannot enumerate, so stay silent instead of reporting the receiver
        // as an unresolved module.
        if is_self_name(&module_name.as_str().fold_lower())
            && resolver.module_id().is_some_and(|module_id| {
                self.db.module_metadata(module_id).module_type
                    == bsl_metadata::ModuleType::FormModule
            })
        {
            for arg in args {
                self.infer_expr(*arg);
            }
            let ret = self
                .infer_form_self_call(module_name, method_name, args, call_expr)
                .unwrap_or_else(|| self.db.unknown());
            return BareReceiverDispatch::Resolved(ret);
        }

        // A form attribute, ordinary-form surface member, or member of `ЭтотОбъект` shadows
        // common-module and global names for a bare receiver. An untyped member reaches this
        // dispatch as `Unknown` and must stay silent rather than be judged as a module name.
        if self.implicit_self_surface_owns_name(&resolver, module_name) {
            for arg in args {
                self.infer_expr(*arg);
            }
            return BareReceiverDispatch::Resolved(self.db.unknown());
        }

        if resolver.user_common_module_exists(self.db, module_name) {
            let arg_presence: Vec<bool> = args
                .iter()
                .map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing))
                .collect();

            if !self.in_manager_module() {
                self.push_inference_diagnostic(
                    InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                        expr: call_expr,
                        module: module_name.clone(),
                    },
                );
            }

            self.push_inference_diagnostic(
                InferenceDiagnostic::MissedRequiredParameterCommonModule {
                    expr: call_expr,
                    callee: method_name.clone(),
                    module: module_name.clone(),
                    args: arg_presence,
                },
            );

            return BareReceiverDispatch::Resolved(self.infer_qualified_call(
                module_name,
                method_name,
                args,
                call_expr,
                true,
                false,
            ));
        }

        // An exported variable of an application module is a user global, so it ranks
        // here exactly as on the bare-name read path: below a common module of the same
        // name, above platform globals. Its value is untyped, so a member called through
        // it is not this call site's to judge; the read of the receiver has already
        // checked the environments the variable is visible in.
        if self.global_read_export(module_name).is_some() {
            return BareReceiverDispatch::Unhandled;
        }

        // A manager module that calls one of its own methods through the object's
        // own name (`ОбъектМетаданных.Метод()`) is a redundant self-qualified
        // access — the method is reachable directly. The name denotes this
        // module's own manager, so the call itself is an ordinary manager-member
        // call: hand the receiver type back and let the one route judge it.
        if let Some((mdo_type, self_name)) =
            crate::this_object::resolve_this_manager_owner(self.db, &resolver)
        {
            if module_name.as_str().fold_lower() == self_name.as_str().fold_lower() {
                self.push_inference_diagnostic(
                    InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                        expr: call_expr,
                        module: module_name.clone(),
                    },
                );
                // The same type the collection-qualified chain produces for its
                // middle segment (`promote_collection_member`), so both spellings
                // resolve through one member lookup rather than two.
                return BareReceiverDispatch::Receiver(self.db.object_manager(
                    mdo_type,
                    self_name.as_str().to_string(),
                    &FixedConfigCtx::ROOT,
                ));
            }
        }

        match crate::platform_global_lookup::try_resolve_platform_global_member(
            self.db,
            module_name,
            method_name,
        ) {
            crate::platform_global_lookup::PlatformGlobalLookup::Resolved {
                ty: return_ty,
                env,
            } => {
                for arg in args {
                    self.infer_expr(*arg);
                }
                self.check_member_env(call_expr, method_name, env, EnvMemberKind::Method);
                self.check_min_platform(call_expr, method_name, || {
                    crate::min_platform::global_member(module_name.as_str(), method_name.as_str())
                });
                self.expr_types.insert(call_expr, self.db.unknown());
                return BareReceiverDispatch::Resolved(return_ty);
            }
            crate::platform_global_lookup::PlatformGlobalLookup::KnownContainerMissingMember => {
                for arg in args {
                    self.infer_expr(*arg);
                }
                self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                    expr: call_expr,
                    receiver_name: module_name.clone(),
                    method_name: method_name.clone(),
                    kind: UnresolvedMethodKind::MethodNotFound,
                });
                return BareReceiverDispatch::Resolved(self.db.unknown());
            }
            crate::platform_global_lookup::PlatformGlobalLookup::NotAContainer => {}
        }

        for arg in args {
            self.infer_expr(*arg);
        }
        let kind = if self.bare_name_verdicts.get(&root_expr) == Some(&BareNameVerdict::Absent) {
            UnresolvedMethodKind::ReceiverNameAbsent
        } else {
            UnresolvedMethodKind::ReceiverNotResolved
        };
        // Nothing typed the receiver, so no library module can be recognised by type
        // here. A security hotspot that goes quiet in that state is worse than one
        // judged by name, so the owner is matched by spelling here and only here.
        // Both unresolved verdicts qualify, and so does a receiver left silent below as
        // a possible form member: neither is evidence that the call is something else.
        if let Some(category) = guarded_module_call(module_name.as_str(), method_name.as_str()) {
            self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                expr: call_expr,
                category,
            });
        }
        // In a form module whose form metadata is not a readable managed form (binary
        // `Form.bin`, or no form metadata at all) the attribute list is unknown, so a bare
        // receiver that resolved to nothing above is most likely a form attribute, element
        // or the main object (`Объект`). Stay silent (untyped) instead of reporting it as an
        // unresolved module. A managed form with readable metadata keeps the precise check.
        let form_surface_unknown = resolver.module_id().is_some_and(|module_id| {
            let metadata = self.db.module_metadata(module_id);
            metadata.module_type == bsl_metadata::ModuleType::FormModule
                && !metadata.form.as_ref().is_some_and(|form| form.is_managed())
        });
        if !form_surface_unknown {
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: call_expr,
                receiver_name: module_name.clone(),
                method_name: method_name.clone(),
                kind,
            });
        }
        BareReceiverDispatch::Resolved(self.db.unknown())
    }

    fn resolve_constant_value_type(&self, mdo_name: &Name) -> Option<TypeId> {
        let mdo = self.db.resolve_metadata_object(
            self.context_file_id,
            bsl_metadata::MdoType::Constant,
            mdo_name.as_str(),
        )?;
        mdo.constant_type.as_ref().map(|attr| {
            let type_ref = hir_def::TypeRef::from_attribute_type(attr);
            TyLoweringContext::new().lower_type_ref_id(self.db, &type_ref)
        })
    }

    fn refine_constant_method(
        &self,
        mdo_name: &Name,
        method_name: &Name,
        return_ty: &mut TypeId,
        params: &mut [TypeId],
    ) {
        let lc = method_name.as_str().fold_lower();
        let is_get = lc == "получить" || lc == "get";
        let is_set = lc == "установить" || lc == "set";
        if !is_get && !is_set {
            return;
        }
        // The platform documents Получить/Установить with «Произвольный» — a
        // placeholder the constant's metadata makes precise, so both wildcard
        // lowerings (Unknown and the sticky Any) are refinable here.
        let is_wildcard = |id: TypeId| id == self.db.unknown() || id == self.db.any();
        let needs_override = (is_get && is_wildcard(*return_ty))
            || (is_set && params.first().is_some_and(|id| is_wildcard(*id)));
        if !needs_override {
            return;
        }
        let Some(value_ty) = self.resolve_constant_value_type(mdo_name) else {
            return;
        };
        if is_get {
            *return_ty = value_ty;
        } else if is_set {
            params[0] = value_ty;
        }
    }

    pub(super) fn refine_constant_candidates(
        &self,
        mdo_name: &Name,
        method_name: &Name,
        candidates: &mut crate::call_resolution::CallCandidateSet,
    ) {
        for candidate in candidates.signatures_mut() {
            let mut params = candidate.params.iter().map(|param| param.ty).collect::<Vec<_>>();
            self.refine_constant_method(
                mdo_name,
                method_name,
                &mut candidate.return_ty,
                &mut params,
            );
            for (param, ty) in candidate.params.iter_mut().zip(params) {
                param.ty = ty;
            }
        }
    }
}
