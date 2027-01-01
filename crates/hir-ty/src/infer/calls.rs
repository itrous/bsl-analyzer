use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn infer_call(
        &mut self,
        call_expr: ExprId,
        callee: ExprId,
        args: &[ExprId],
    ) -> TypeId {
        let callee_expr = self.body.expr(callee);
        if let Expr::Field { base, field } = callee_expr {
            let base_id = ExprId::from_idx(*base);
            let method_name = field.clone();

            let mut receiver_ty = self.infer_expr(base_id);
            if let Some(checked) = self.type_checked_receiver(base_id) {
                self.checked_receivers.insert(base_id, checked);
                // A check proves only what it names, so it overrides inference only where it
                // says something new. The part of the inferred type already assignable to the
                // proven one is confirmed and kept: replacing it with the bare checked type
                // would drop detail the check never spoke of (a query result's columns).
                receiver_ty = self.confirmed_by_type_check(receiver_ty, checked).unwrap_or(checked);
                self.expr_types.insert(base_id, receiver_ty);
            }

            if let Some(value) =
                crate::method_resolution::data_object_or_empty(self.db, receiver_ty)
            {
                receiver_ty = value;
            }

            if !self.is_unknown(receiver_ty) {
                self.report_self_qualified_manager_diagnostic(callee, base_id, receiver_ty);
            }

            if self.is_unknown(receiver_ty) {
                let base_expr = self.body.expr(base_id).clone();
                if let Expr::Path(path_name) = base_expr {
                    match self.dispatch_bare_ident_field_call(
                        &path_name,
                        &method_name,
                        args,
                        base_id,
                        callee,
                    ) {
                        BareReceiverDispatch::Resolved(return_ty) => {
                            self.expr_types.insert(callee, self.db.unknown());
                            return return_ty;
                        }
                        BareReceiverDispatch::Receiver(ty) => receiver_ty = ty,
                        BareReceiverDispatch::Unhandled => {}
                    }
                }
            }

            for arg in args {
                self.infer_expr(*arg);
            }

            let workspace_receiver_ty =
                crate::this_object::coerce_to_metadata_ref_id(self.db, receiver_ty)
                    .unwrap_or(receiver_ty);
            let workspace_receiver_kind = self.db.lookup_type(workspace_receiver_ty);
            self.report_guarded_type_call(callee, base_id, workspace_receiver_ty, &method_name);
            if let TypeKind::CommonModule(facet) = &workspace_receiver_kind {
                let module = hir_def::Name::new(&facet.name);
                if let Some(category) = guarded_module_call(&facet.name, method_name.as_str()) {
                    self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                        expr: callee,
                        category,
                    });
                }
                // A bare module name as receiver (not a variable that holds a module) keeps the
                // self-qualified-access and missed-parameter diagnostics that the name dispatch
                // emits — the handlers filter further (TwoLevel only fires when the called module
                // is the current one). A local receiver is excluded by the same ownership verdict
                // used for its read, including the registration's compile environment.
                let mut static_receiver = false;
                let mut through_self = false;
                if let Expr::Path(recv) = self.body.expr(base_id) {
                    let recv = recv.clone();
                    if !self
                        .body_owns_bare_name_at(&recv, base_id, BareNameUse::ReadValue)
                        .assigned_in_body
                    {
                        static_receiver = true;
                        // The body lowering already judges a call through `ЭтотОбъект`.
                        through_self = matches!(
                            self.bare_name_resolutions.get(&base_id),
                            Some((BareNameOrigin::SelfName, _))
                        );
                        if !through_self {
                            let arg_presence: Vec<bool> = args
                                .iter()
                                .map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing))
                                .collect();
                            if !self.in_manager_module() {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                                        expr: callee,
                                        module: module.clone(),
                                    },
                                );
                            }
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::MissedRequiredParameterCommonModule {
                                    expr: callee,
                                    callee: method_name.clone(),
                                    module: module.clone(),
                                    args: arg_presence,
                                },
                            );
                        }
                    }
                }
                let return_ty = if through_self {
                    self.infer_self_common_module_call(&module, &method_name, args, callee)
                } else {
                    if !static_receiver
                        && !self.checked_receivers.contains_key(&base_id)
                        && (self.method_resolves_on_alternate_assignment(
                            base_id,
                            receiver_ty,
                            &method_name,
                        ) || self.branch_guard_rules_out_every_reaching_def(base_id))
                    {
                        self.expr_types.insert(callee, self.db.unknown());
                        return self.db.unknown();
                    }
                    let suppress_unresolved =
                        !static_receiver && self.receiver_may_hold_open_result(base_id);
                    self.infer_qualified_call(
                        &module,
                        &method_name,
                        args,
                        callee,
                        static_receiver,
                        suppress_unresolved,
                    )
                };
                self.expr_types.insert(callee, self.db.unknown());
                return return_ty;
            }
            // The spelled-out-chain report belongs to the manager receiver, not to
            // whether a user method answers, so it fires before resolution — the
            // same position it held when this was three separate branches.
            if let TypeKind::ObjectManager(facet) = &workspace_receiver_kind {
                self.report_spelled_out_chain_diagnostics(
                    call_expr,
                    base_id,
                    facet.mdo,
                    &hir_def::Name::new(&facet.name),
                    &method_name,
                    args,
                );
            }

            let resolver = self.get_resolver();
            match crate::method_resolution::resolve_user_call(
                self.db,
                receiver_ty,
                &method_name,
                &resolver,
            ) {
                crate::method_resolution::UserCallTarget::Method(hit) => {
                    let crate::method_resolution::UserCall { route, resolution, mdo_name } = hit;
                    if !resolution.is_export && !self.receiver_may_hold_open_result(base_id) {
                        // The object route names the COERCED receiver, the other two
                        // the one as written; the spellings differ only on
                        // `ЭтотОбъект`/`ЭтотМенеджер`.
                        let named_ty = match route {
                            crate::method_resolution::UserCallRoute::ObjectModule => {
                                workspace_receiver_ty
                            }
                            _ => receiver_ty,
                        };
                        let receiver_name = receiver_display_name(self.db, named_ty)
                            .unwrap_or_else(|| mdo_name.clone());
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                            expr: callee,
                            receiver_name,
                            method_name: method_name.clone(),
                            kind: UnresolvedMethodKind::MethodNotExport,
                        });
                    }
                    if matches!(
                        workspace_receiver_kind,
                        TypeKind::MetadataRef(ref facet)
                            if matches!(facet.kind, hir_def::ty::MetadataKind::ExternalDataProcessorObject | hir_def::ty::MetadataKind::ExternalReportObject)
                    ) {
                        self.check_external_object_callee_env(
                            callee,
                            &method_name,
                            resolution.method_id,
                        );
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    self.user_call_targets.insert(callee, vec![resolution.method_id]);
                    let return_ty =
                        self.effective_local_return(resolution.method_id).unwrap_or_else(|| {
                            self.documented_return(resolution.method_id, resolution.return_type)
                        });
                    let Ok(candidates) = crate::user_call_candidates::for_resolved_method(
                        self.db,
                        resolution.method_id,
                        return_ty,
                    ) else {
                        return self.db.unknown();
                    };
                    return self.record_candidate_call_arg_binding(callee, args, candidates);
                }
                crate::method_resolution::UserCallTarget::BodyUnread => {
                    // Fall through exactly like a missing user method: the platform
                    // surface is still worth resolving. Only the verdict is barred.
                    self.calls_with_unread_target.insert(callee);
                }
                crate::method_resolution::UserCallTarget::NotUserMethod => {}
            }

            self.report_search_by_literal(
                call_expr,
                callee,
                base_id,
                receiver_ty,
                &method_name,
                args,
            );

            let refine_ctx = crate::method_lookup::RefineCtx {
                db: self.db,
                file_id: self.context_file_id,
                owner: self.owner,
                body: &self.body,
                dispatch_expr_id: callee,
                receiver_expr_id: base_id,
                call_args: args,
            };
            let result = match (!self.is_platform_member_removed(receiver_ty, &method_name, false))
                .then(|| {
                    crate::method_lookup::lookup_method_with_refinement(
                        self.db,
                        receiver_ty,
                        &method_name,
                        Some(&refine_ctx),
                    )
                })
                .flatten()
            {
                Some(info) => {
                    self.push_deprecated_platform_member_diagnostic(
                        callee,
                        receiver_ty,
                        &method_name,
                        false,
                    );
                    self.check_member_env(callee, &method_name, info.env, EnvMemberKind::Method);
                    self.check_min_platform_type_member(callee, receiver_ty, &method_name, false);
                    let mut candidates = info.candidates;
                    let arg_idxs: Vec<ExprIdx> = args.iter().map(|arg| arg.to_idx()).collect();
                    self.select_returns_by_type_argument(&mut candidates, &arg_idxs);
                    if self.form_self_receiver_name(base_id).is_some() {
                        if let Some(value_ty) =
                            self.form_attribute_to_value_return(&method_name, args)
                        {
                            for signature in candidates.signatures_mut() {
                                signature.return_ty = value_ty;
                            }
                        }
                    }
                    if let Some(value_ty) =
                        self.map_key_answer(call_expr, base_id, receiver_ty, &method_name, args)
                    {
                        for signature in candidates.signatures_mut() {
                            signature.return_ty = value_ty;
                        }
                    }
                    // Same coercion the user cascade dispatched on: the manager
                    // receiver and the workspace receiver are one value.
                    if let TypeKind::ObjectManager(facet) = &workspace_receiver_kind {
                        if facet.mdo == bsl_metadata::MdoType::Constant {
                            let mdo_name = hir_def::Name::new(&facet.name);
                            self.refine_constant_candidates(
                                &mdo_name,
                                &method_name,
                                &mut candidates,
                            );
                        }
                    }
                    let ret = self.record_candidate_call_arg_binding(callee, args, candidates);
                    self.report_search_in_loop(call_expr, callee, receiver_ty, &method_name);
                    ret
                }
                None => {
                    // `ЭтотОбъект.Метод()` in a managed form module. The form type
                    // carries no such platform member, so the module's own methods
                    // and the main attribute's form extension are the receiver's
                    // remaining surface — resolve and judge the methods exactly as
                    // the equivalent bare call, and report a miss of both: unlike a
                    // bare name, a self receiver has nowhere else to look.
                    if let Some(self_name) = self.form_self_receiver_name(base_id) {
                        let result = self
                            .infer_form_self_call(&self_name, &method_name, args, callee)
                            .unwrap_or_else(|| {
                                // `Прочитать`/`Записать` of an object form,
                                // `УстановитьТекущийВариант` of a report form.
                                if !self.implicit_receiver_owns_method(&method_name) {
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::UnresolvedMethodCall {
                                            expr: callee,
                                            receiver_name: self_name,
                                            method_name: method_name.clone(),
                                            kind: UnresolvedMethodKind::MethodNotFound,
                                        },
                                    );
                                }
                                self.db.unknown()
                            });
                        self.expr_types.insert(callee, self.db.unknown());
                        return result;
                    }
                    if !self.checked_receivers.contains_key(&base_id)
                        && (self.method_resolves_on_alternate_assignment(
                            base_id,
                            receiver_ty,
                            &method_name,
                        ) || self.branch_guard_rules_out_every_reaching_def(base_id)
                            || self.receiver_may_hold_open_result(base_id))
                    {
                        // Inference is sequential, so at this use the variable
                        // carries the type of its textually-last assignment even
                        // when that assignment lives in a sibling branch that
                        // cannot reach this use. If any other recorded assignment
                        // type resolves the method, the receiver type is a
                        // cross-branch artefact — stay silent instead of
                        // reporting a false unresolved call.
                        //
                        // The branch guard covers the other half: the definitions
                        // that do reach this use may all be ruled out by the
                        // condition the branch settled, and then nothing about the
                        // receiver is established here either.
                        //
                        // Neither applies to a receiver whose type a type check
                        // proved: that type is authoritative, whatever the reaching
                        // definitions establish or fail to establish on their own.
                    } else if let Some(receiver_name) = receiver_display_name(self.db, receiver_ty)
                        .or_else(|| self.record_sets_miss_receiver_name(receiver_ty, &method_name))
                    {
                        if self.form_data_method_miss_allowed(base_id, receiver_ty, &method_name) {
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::UnresolvedMethodCall {
                                    expr: callee,
                                    receiver_name,
                                    method_name: method_name.clone(),
                                    kind: UnresolvedMethodKind::MethodNotFound,
                                },
                            );
                        }
                    } else if let Some(platform_type) =
                        self.closed_platform_type_candidate(receiver_ty)
                    {
                        // A platform type whose member surface is attested as
                        // complete is a closed receiver: the extract lists every
                        // method it has, so a miss is the platform's own answer
                        // and not a gap in the corpus — provided the receiver
                        // holds such a type on every path reaching the call, not
                        // only on the one the walk saw last. The name is the
                        // receiver to the reader — the platform type in the
                        // spelling the corpus uses.
                        if self.is_closed_platform_object(receiver_ty, MemberSurface::Methods) {
                            if self.platform_method_miss_holds_on_every_path(base_id, &method_name)
                            {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::UnresolvedMethodCall {
                                        expr: callee,
                                        receiver_name: hir_def::Name::new(&platform_type),
                                        method_name: method_name.clone(),
                                        kind: UnresolvedMethodKind::MethodNotFound,
                                    },
                                );
                            }
                        } else {
                            let base_expr = self.body.expr(base_id).clone();
                            if let Expr::Path(receiver_path_name) = base_expr {
                                if matches!(
                                crate::platform_global_lookup::try_resolve_platform_global_member(
                                    self.db,
                                    &receiver_path_name,
                                    &method_name,
                                ),
                                crate::platform_global_lookup::PlatformGlobalLookup::KnownContainerMissingMember
                            ) {
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::UnresolvedMethodCall {
                                            expr: callee,
                                            receiver_name: receiver_path_name,
                                            method_name: method_name.clone(),
                                            kind: UnresolvedMethodKind::MethodNotFound,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    self.db.unknown()
                }
            };
            self.expr_types.insert(callee, self.db.unknown());
            return result;
        }

        let bare_callee_name: Option<hir_def::Name> = match callee_expr {
            Expr::Path(n) => Some(n.clone()),
            _ => None,
        };

        // A global common module's exported method is callable unqualified — it extends
        // the global context, so it shadows a same-named platform global function. A
        // same-module method (checked here) still wins, keeping Local → Module → Global-CM
        // → Platform precedence.
        // Judged before the early return below: that return withholds a verdict when
        // some global module body could not be read, because an unknown export may
        // own the name and the platform contract would be the wrong yardstick. This
        // verdict is about who owns the name, not about the argument contract, and a
        // stranger's unreadable body must not silence it.
        if let Some(name) = &bare_callee_name {
            let name = name.clone();
            if let Some(category) = guarded_global_call(name.as_str()) {
                if !self.in_dead_branch && !self.in_dead_mode && !self.is_call_name_shadowed(&name)
                {
                    self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                        expr: callee,
                        category,
                    });
                }
            }
        }

        // Variables never own a call name: a parameter, a `Перем` (in the body or the
        // module) or an implicit local named like a method leaves `Имя(...)` calling the
        // method — the module's own, a global export or the platform's. Checked on
        // 8.3.17 and 8.3.27; BSL has no way to call a variable's value.
        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) {
                if let Some(ret) = self.resolve_bare_global_export(name, args, callee) {
                    return ret;
                }
                // The name is not in the known global surface — but if a visible global
                // common module has a body nobody could read, that surface is not the
                // whole one. The unknown body may export this very name, and a global
                // export shadows the platform global, so falling through to the platform
                // signature would measure the call against a contract that never applied.
                if self.global_surface_partly_unknown {
                    for arg in args {
                        self.infer_expr(*arg);
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    return self.db.unknown();
                }
            }
        }

        if let Some(name) = &bare_callee_name {
            if let Some(ret) = self.resolve_bare_receiver_call_over_global(name, args, callee) {
                return ret;
            }
        }

        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) || is_proceed_with_call_name(name) {
                let name = name.clone();
                let target = self.db.target_platform_version();
                let removed_global = !is_proceed_with_call_name(&name)
                    && bsl_platform::PlatformDataInner::instance()
                        .get_global_function(name.as_str())
                        .is_some_and(|f| f.is_removed_in(target.as_deref()));
                if let Some(sigs) = (!removed_global)
                    .then(|| builtin::builtin_functions().get(name.as_str()))
                    .flatten()
                {
                    debug_assert!(
                        !sigs.is_empty(),
                        "BuiltinFunctions::get must never return an empty overload set"
                    );

                    if let Some(first) = sigs.first() {
                        self.check_member_env(
                            callee,
                            &name,
                            first.env(),
                            EnvMemberKind::GlobalFunction,
                        );
                    }
                    // Platform version / compatibility checks apply only when no shadowed
                    // global export or user declaration owns this bare name.
                    if (self.min_platform.is_some() || self.compat_mode.is_some())
                        && !self.is_call_name_shadowed(&name)
                    {
                        self.check_min_platform(callee, &name, || {
                            crate::min_platform::global_function(name.as_str())
                        });
                        self.check_compat_mode(callee, &name, || {
                            crate::compat_mode::hidden_global(name.as_str())
                        });
                    }

                    for arg in args {
                        self.infer_expr(*arg);
                    }
                    if let Some(function) =
                        crate::metadata_path::MetadataPathFunction::of(name.as_str())
                    {
                        self.check_metadata_path_argument(function, &name, args);
                    }
                    let Some(callable) = builtin::builtin_functions().callable_id(name.as_str())
                    else {
                        return self.db.unknown();
                    };
                    let Ok(mut candidates) = crate::call_resolution::CallCandidateSet::try_from(
                        sigs.iter()
                            .enumerate()
                            .map(|(ordinal, signature)| {
                                signature.to_call_signature(self.db, callable, ordinal)
                            })
                            .collect::<Vec<_>>(),
                    ) else {
                        return self.db.unknown();
                    };
                    // Weaving `&Вместо`: a bare `ПродолжитьВызов(...)` invokes the original base
                    // method, so (a) its result is that method's return type, not the platform
                    // global's generic return, and (b) it must pass a valid argument count for that
                    // method — the platform global is variadic, so the arity check above never fires
                    // and the base-method arity is enforced here instead. Both apply only inside a
                    // `&Вместо` interceptor (`proceed_*` are `None` everywhere else → no change).
                    if is_proceed_with_call_name(&name) {
                        if let Some(base_method) = self.proceed_base {
                            self.user_call_targets.entry(callee).or_default().push(base_method);
                        }
                        if let Some(proceed_ty) = self.proceed_return {
                            for candidate in candidates.signatures_mut() {
                                candidate.return_ty = proceed_ty;
                            }
                        }
                    }
                    let ret = self.record_candidate_call_arg_binding(callee, args, candidates);
                    if self.loop_depth > 0
                        && crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "Строка",
                            "String",
                        )
                        && args.len() == 1
                        && !self.is_call_name_shadowed(&name)
                        && self.platform_read_call_is_resolved(callee, true)
                        && self
                            .expr_types
                            .get(&args[0])
                            .is_some_and(|ty| self.is_object_reference(*ty))
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                            expr: call_expr,
                            kind: ImplicitDatabaseReadKind::RefPresentation {
                                cause: RefPresentationCause::Cast,
                            },
                        });
                    }
                    if self.loop_depth > 0 {
                        // `СтрШаблон` takes the template first; every later argument is printed.
                        let first_printed = if crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "СтрШаблон",
                            "StrTemplate",
                        ) {
                            Some(1)
                        } else if crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "Сообщить",
                            "Message",
                        ) {
                            Some(0)
                        } else {
                            None
                        };
                        if let Some(first) = first_printed {
                            if !self.is_call_name_shadowed(&name)
                                && self.platform_read_call_is_resolved(callee, true)
                            {
                                for &arg in args.iter().skip(first) {
                                    if self
                                        .expr_types
                                        .get(&arg)
                                        .is_some_and(|ty| self.is_object_reference(*ty))
                                    {
                                        self.push_inference_diagnostic(
                                            InferenceDiagnostic::ImplicitDatabaseRead {
                                                expr: arg,
                                                kind: ImplicitDatabaseReadKind::RefPresentation {
                                                    cause: RefPresentationCause::Call {
                                                        name: name.clone(),
                                                    },
                                                },
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let ret = self.refine_first_argument_return(&name, args, ret);
                    if is_proceed_with_call_name(&name) {
                        if let Some((required, total)) = self.proceed_arity {
                            if args.len() < required || args.len() > total {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::MismatchedArgCount {
                                        call_expr: callee,
                                        required_count: required,
                                        total_count: total,
                                        found: args.len(),
                                        version_limit: None,
                                    },
                                );
                            }
                        }
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    return ret;
                }
            }
        }

        // The exact EDT catalog contains a handful of current global functions
        // absent from the older HBK signature corpus. They are still known
        // callables; infer arguments and availability, but keep the return type
        // unknown until a signature is available.
        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) {
                let target = self.db.target_platform_version();
                if let Some(symbol) = bsl_platform::PlatformGlobalCatalog::instance()
                    .lookup_for_target(target.as_deref(), name.as_str())
                {
                    if symbol.kind == bsl_platform::PlatformGlobalKind::Function
                        && symbol.capabilities.callable == Some(true)
                    {
                        let availability = hir_def::execution_env::EnvFlags::from_platform_context(
                            symbol.context.as_ref(),
                        );
                        self.check_member_env(
                            callee,
                            name,
                            availability,
                            EnvMemberKind::GlobalFunction,
                        );
                        self.check_min_platform(callee, name, || {
                            crate::min_platform::global_function(name.as_str())
                        });
                        if self.compat_mode.is_some() && !self.is_call_name_shadowed(name) {
                            self.check_compat_mode(callee, name, || {
                                crate::compat_mode::hidden_global(name.as_str())
                            });
                        }
                        for arg in args {
                            self.infer_expr(*arg);
                        }
                        self.expr_types.insert(callee, self.db.unknown());
                        return self.db.unknown();
                    }
                }
            }
        }

        let callee_ty = self.infer_bare_call_callee(callee);

        for arg in args {
            self.infer_expr(*arg);
        }

        let callee_kind = self.db.lookup_type(callee_ty);
        if let TypeKind::Function(facet) = callee_kind {
            let candidates = crate::call_resolution::CallCandidateSet::from_function_facet(facet);
            self.record_candidate_call_arg_binding(callee, args, candidates);
            return facet.returns;
        }
        // The callee expression typed above reads the name as a VALUE, so a variable of the
        // name — parameter, `Перем`, implicit local (`Соединение = Соединение(...)` in BSP) —
        // answered it. The call itself looks among methods only.
        if let Some(name) = bare_callee_name.as_ref() {
            if let Some(return_ty) = self.infer_local_method_call(name, args, callee) {
                return return_ty;
            }
            // The verdict recorded for the callee is about a value read. When a variable
            // answered that read it says nothing about the call, which needs the verdict
            // the cascade gives with no variable: a name no method owns does not compile
            // even with a parameter of that name in scope.
            let verdict = if self.variable_holds_name(name) {
                // The callee flag is already restored here, so the call is named explicitly.
                match self.bare_name_miss(MemberSurface::Methods) {
                    BareNameResolution::Absent => BareNameVerdict::Absent,
                    _ => BareNameVerdict::Indeterminate,
                }
            } else {
                self.bare_name_verdicts
                    .get(&callee)
                    .copied()
                    .unwrap_or(BareNameVerdict::Indeterminate)
            };
            self.report_absent_bare_call(name, callee, verdict);
            if let Some(value_ty) = self.form_attribute_to_value_return(name, args) {
                return value_ty;
            }
        }
        self.db.unknown()
    }

    /// A literal metadata path given to the platform function `name`
    /// ([`crate::metadata_path`]). Judged only in a module of the main configuration or
    /// of its extension, and only where the call really reaches the platform function:
    /// an external processor, a loose module or a project without the main
    /// configuration names objects of a configuration the analyzer cannot read, and a
    /// method of the module or a global export of the same name takes the call over.
    fn check_metadata_path_argument(
        &mut self,
        function: crate::metadata_path::MetadataPathFunction,
        name: &hir_def::Name,
        args: &[ExprId],
    ) {
        let Some(&path_expr) = args.first() else {
            return;
        };
        if self.bare_module_method_exists(name) || self.is_call_name_shadowed(name) {
            return;
        }
        self.check_metadata_path_literal(function, path_expr);
    }

    /// String arguments of `Новый ОписаниеТипов(...)`: type names, judged like the
    /// argument of `Тип` ([`crate::metadata_path`]). Of the two constructor forms —
    /// `(<Типы>, <Квалификаторы>…)` and `(<Исходное описание>, <Добавляемые типы>,
    /// <Вычитаемые типы>, <Квалификаторы>…)` — a string in one of the first three
    /// positions is a list of type names in either: qualifiers are never strings.
    pub(super) fn check_type_description_arguments(&mut self, args: &[ExprId]) {
        for &arg in args.iter().take(3) {
            self.check_metadata_path_literal(
                crate::metadata_path::MetadataPathFunction::TypeDescription,
                arg,
            );
        }
    }

    /// `Новый ОписаниеТипов("Строка", , , , <Квалификаторы>)`: with the added and the removed
    /// types both omitted, the platform takes a list of types in the place of the source
    /// description, although the help documents the list for the other form only. With either
    /// of the two present it answers «Type mismatch» (run on 8.3.24 and 8.3.27).
    pub(super) fn accept_type_list_as_source_description(
        &self,
        candidates: &mut crate::call_resolution::CallCandidateSet,
        args: &[ExprIdx],
    ) {
        let omitted = |position: usize| {
            args.get(position)
                .is_some_and(|arg| matches!(self.body.expr(ExprId::from_idx(*arg)), Expr::Missing))
        };
        if !omitted(1) || !omitted(2) {
            return;
        }
        let lower =
            |raw: &str| crate::lower::type_string::lower_param_type_string_typeid(self.db, raw);
        let source_description = lower("ОписаниеТипов");
        let accepted = self.db.union(vec![source_description, lower("Массив, Строка")]);
        for candidate in candidates.signatures_mut() {
            if let Some(first) = candidate.params.first_mut() {
                if first.ty == source_description {
                    first.ty = accepted;
                }
            }
        }
    }

    /// The literal `path_expr` judged as the metadata path `function` takes; silent on
    /// any other expression.
    fn check_metadata_path_literal(
        &mut self,
        function: crate::metadata_path::MetadataPathFunction,
        path_expr: ExprId,
    ) {
        let Expr::Literal(Literal::String(text)) = self.body.expr(path_expr) else {
            return;
        };
        let text = text.clone();
        // While the host loads the workspace every configuration reads as empty.
        if !self.db.workspace_load_complete()
            || self.in_uncompiled_branch
            || self.module_compiles_nowhere()
            || !self.db.file_has_visible_config(self.context_file_id)
        {
            return;
        }
        let resolver = crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        let missing = crate::metadata_path::missing_metadata(function, &text, &resolver);
        if missing.is_empty() {
            return;
        }
        // Asked of a miss only: the answer looks for `Configuration.xml` on disk.
        if !self.db.file_in_main_configuration(self.context_file_id) {
            return;
        }
        // The module sees the base configuration and its own extension only, while at run
        // time every extension of the infobase is applied: an object or a value another
        // extension of the workspace adds is there when the call runs.
        let inventory = self.db.configurations_inventory();
        let workspace = crate::object_resolver::ConfigsObjectResolver(&inventory);
        let missing_in_workspace =
            crate::metadata_path::missing_metadata(function, &text, &workspace);
        for missing in missing {
            if missing_in_workspace.contains(&missing) {
                self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMetadataPath {
                    expr: path_expr,
                    missing,
                });
            }
        }
    }
}
