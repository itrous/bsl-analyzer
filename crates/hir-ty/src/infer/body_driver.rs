use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn record_candidate_call_arg_binding(
        &mut self,
        call_expr: ExprId,
        args: &[ExprId],
        mut candidates: crate::call_resolution::CallCandidateSet,
    ) -> TypeId {
        let min_platform = self.effective_min_platform();
        if let Some(minimum) = min_platform {
            candidates.lower_to_platform(minimum);
        }
        let argument_types = args
            .iter()
            .map(|arg| self.expr_types.get(arg).copied().unwrap_or_else(|| self.db.unknown()))
            .collect::<Vec<_>>();
        let projection = crate::call_binding::resolve_binding(self.db, candidates, &argument_types);
        let return_ty = projection.semantic.resolution.return_ty;
        if !self.body.is_recovered(call_expr) {
            self.call_arg_bindings.push(CallArgBinding {
                owner: self.owner,
                call_expr,
                args: args.to_vec(),
                candidate: projection.semantic,
                in_dead_branch: self.in_dead_branch,
                min_platform,
            });
        }
        return_ty
    }

    /// Narrows the declared return of a first-argument-typed builtin (see
    /// [`builtin::returns_first_argument_type`]) to that argument's type. A first argument
    /// inside the comparable family narrows; a foreign one says nothing about which variant
    /// runs, so the declared union stays. An unknown one leaves the result unknown: the
    /// declared union would claim `Строка` for `Макс(Параметр, 1)` and accuse the next
    /// number-only consumer (`Формат(..., "ЧГ=0")`) on the strength of nothing.
    /// The rule is the platform function's: a module method or a global export that owns
    /// the name answers for its own result. A same-named variable does not take the name
    /// over (see [`Self::is_call_name_shadowed`]), so the narrowing stays there.
    pub(super) fn refine_first_argument_return(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        declared: TypeId,
    ) -> TypeId {
        if !builtin::returns_first_argument_type(name.as_str())
            || self.bare_module_method_exists(name)
            || self.is_call_name_shadowed(name)
        {
            return declared;
        }
        let Some(first) = args.first().and_then(|arg| self.expr_types.get(arg)).copied() else {
            return declared;
        };
        if self.is_unknown(first) {
            return first;
        }
        let comparable = |ty: TypeId| {
            matches!(
                self.db.lookup_type(ty),
                TypeKind::Number(_) | TypeKind::String(_) | TypeKind::Date(_) | TypeKind::Boolean
            )
        };
        let narrows = match self.db.lookup_type(first) {
            TypeKind::Union(arms) => arms.iter().all(|arm| comparable(*arm)),
            _ => comparable(first),
        };
        if narrows {
            first
        } else {
            declared
        }
    }

    /// An `&ИзменениеИКонтроль` splice is inferred against the base form. An item
    /// the extension's own `Form.xml` adds is not a miss on that form.
    pub(super) fn extension_form_lists_item(&self, field: &hir_def::Name) -> bool {
        let Some(extension) = self.effective_extension else { return false };
        self.db
            .module_metadata(extension)
            .form
            .as_ref()
            .is_some_and(|form| form.find_element(field.as_str()).is_some())
    }

    /// A `&НаСервереБезКонтекста` / `&НаКлиентеНаСервереБезКонтекста` method has no
    /// form in scope: there a bare `Элементы = …` or `Параметры = …` declares a local,
    /// as the platform runs it, instead of writing the form's property.
    pub(super) fn in_method_without_form_context(&self) -> bool {
        !crate::owner_has_form_context(self.db, self.context_file_id, self.owner)
    }

    /// Gives a parameter the fields its doc-comment declares, for use inside the method's own body.
    ///
    /// The materialised signature serves calls from the outside; within the body a parameter is a
    /// binding with no reaching write, and bare-name resolution answers `Unknown` for it. Without
    /// this seed a documented structure is offered at every call site and nowhere in the method
    /// that receives it.
    ///
    /// Ordinary modules only: effective (`&ИзменениеИКонтроль`) and weaving inference build their
    /// symbols differently, and are left exactly as they were.
    pub(super) fn seed_documented_structure_parameters(&mut self) {
        let DefWithBodyId::Method(local_id) = self.owner else {
            return;
        };
        if self.local_symbols.is_some() || self.weaving_base.is_some() {
            return;
        }

        let module = hir_def::ModuleId::new(self.context_file_id);
        let method_id = hir_def::MethodId { module, local_id };
        let Some(method_symbol) = self.db.interface_method(method_id) else {
            return;
        };
        if method_symbol.docs.is_none() {
            return;
        }

        let signature = crate::method_resolution::materialise_signature(
            self.db,
            &method_symbol,
            self.db.map_key_types_enabled(),
        );
        // A parameter documented by pointing at another method is seeded from that method's
        // documentation; one documented inline keeps the type the signature already lowered.
        let referenced = crate::doc_see::doc_see_signature_query(
            self.db,
            hir_def::MethodIdInput::new(self.db, method_id),
        );
        for (index, (binding, ty)) in
            self.body.params().zip(signature.params.iter().copied()).enumerate()
        {
            let ty = referenced.param(index).unwrap_or(ty);
            if !crate::lower::doc_structure::is_doc_structure(self.db, ty)
                && !crate::lower::doc_structure::is_doc_keyed_map(self.db, ty)
                && !crate::lower::doc_structure::is_doc_query_result_selection(self.db, ty)
            {
                continue;
            }
            self.binding_types.insert(binding, ty);
            let name = NormName::intern(self.body.binding(binding).name.as_str());
            self.var_types.insert(name, ty);
        }
    }

    /// Neither an effective (`&ИзменениеИКонтроль`) body nor an extension body woven into a base
    /// module: there a bare call may reach another method than the module's own text names.
    fn infers_ordinary_body(&self) -> bool {
        self.local_symbols.is_none() && self.weaving_base.is_none()
    }

    /// A module variable, a form member, or a by-reference parameter outlives the assignment or
    /// may alias another name: other code may add keys to the structure it holds, so the
    /// function's return says nothing of the keys at a later read.
    fn drop_returned_structures_owned_outside_body(&mut self) {
        let returned: Vec<String> = self
            .structure_shapes
            .iter()
            .filter(|(_, shape)| shape.is_returned_by_call())
            .map(|(name, _)| name.clone())
            .collect();
        for name in returned {
            if self.owned_outside_body(&Name::new(&name))
                || super::text_flow::is_non_val_param(&self.body, &name)
            {
                self.structure_shapes.remove(&name);
            }
        }
    }

    /// The single method of this module that `callee` resolved to in an ordinary body, when its
    /// declaration compiles in every mode reachable here (otherwise another compilation mode may
    /// dispatch the bare name to a global export instead).
    fn local_returned_structure_callee(&self, callee: ExprId) -> Option<hir_def::MethodId> {
        if !self.infers_ordinary_body() {
            return None;
        }
        let [method] = self.user_call_targets.get(&callee)?.as_slice() else {
            return None;
        };
        if method.module.file_id != self.context_file_id {
            return None;
        }
        let decl = self.db.interface_method(*method)?;
        if decl.preproc_contradiction {
            return None;
        }
        let [def_sf, def_st] = decl.preproc_modes.definite;
        let covers = self.possible_server_false.without(def_sf).is_empty()
            && self.possible_server_true.without(def_st).is_empty()
            && (self.possible_mobile & !decl.preproc_modes.definite_mobile) == 0;
        covers.then_some(*method)
    }

    /// Whether `callee` actually resolved to `expected` in this body's compilation environment.
    pub(super) fn confirms_returned_structure_callee(
        &self,
        callee: ExprId,
        expected: hir_def::MethodId,
    ) -> bool {
        self.local_returned_structure_callee(callee) == Some(expected)
    }

    /// The closed type of the structure `receiver` is, when it is a direct call of this module's
    /// own function (or a still-closed local holding a union of such structures) that hands over a
    /// complete key set without `field`. The call itself keeps an open type: nothing would track
    /// the writes made through an alias of its result.
    pub(super) fn returned_structure_without_field(
        &self,
        receiver: ExprId,
        receiver_ty: TypeId,
        field: &Name,
    ) -> Option<TypeId> {
        if let Expr::Path(_) = self.body.expr(receiver) {
            return (self.holds_closed_returned_structure(receiver)
                && matches!(self.db.lookup_type(receiver_ty), TypeKind::Union(_))
                && crate::structure_returns::is_closed_structure_without_field(
                    self.db,
                    receiver_ty,
                    field.as_str(),
                ))
            .then(|| crate::structure_returns::closed_structure_display_ty(self.db, receiver_ty));
        }
        let Expr::Call { callee, .. } = self.body.expr(receiver) else { return None };
        if !matches!(self.body.expr_idx(*callee), Expr::Path(_)) {
            return None;
        }
        let method = self.local_returned_structure_callee(ExprId::from_idx(*callee))?;
        let input = MethodIdInput::new(self.db, method);
        let keys = crate::structure_returns::returned_structure_query(self.db, input).as_ref()?;
        let closed = crate::structure_returns::close_over_key_names(
            self.db,
            receiver_ty,
            keys.fields.iter().map(|f| f.name.as_str()),
        )?;
        let display = crate::structure_returns::closed_structure_display_ty(self.db, closed);
        let TypeKind::Structure(facet) = self.db.lookup_type(display) else { return None };
        crate::structure_keys::structure_projection_field(facet, field.as_str())
            .is_none()
            .then_some(display)
    }

    /// Whether this local still holds a proven-closed key set from its call site.
    fn holds_closed_returned_structure(&self, receiver: ExprId) -> bool {
        let Expr::Path(name) = self.body.expr(receiver) else { return false };
        self.structure_shapes.get(&name.as_str().fold_lower()).is_some_and(|shape| {
            shape.is_closed()
                && shape.returned_by_callee().is_some_and(|(callee, method)| {
                    self.confirms_returned_structure_callee(callee, method)
                })
        })
    }

    /// Whether the keys known for this local come from the function it was assigned from.
    pub(super) fn holds_returned_structure(&self, receiver: ExprId) -> bool {
        let Expr::Path(name) = self.body.expr(receiver) else { return false };
        self.structure_shapes
            .get(&name.as_str().fold_lower())
            .and_then(crate::structure_keys::StructureShape::returned_by_callee)
            .is_some_and(|(callee, method)| self.confirms_returned_structure_callee(callee, method))
    }

    /// Collects the body's literal-key map facts and keeps constructor answers only for roots
    /// that are locals of this body: a parameter or a name owned outside the body was something
    /// else before the constructor ran.
    pub(super) fn collect_map_key_facts(&mut self) -> Option<crate::map_keys::MapKeyFacts> {
        if !self.db.map_key_types_enabled() || !crate::map_keys::body_reads_literal_key(&self.body)
        {
            return None;
        }
        let mut facts = crate::map_keys::collect_map_key_facts(&self.body);
        let params: FxHashSet<String> = self
            .body
            .params()
            .map(|binding| self.body.binding(binding).name.as_str().fold_lower())
            .collect();
        let rejected: FxHashSet<String> = facts
            .answer_roots()
            .into_iter()
            .filter(|root| params.contains(root) || self.owned_outside_body(&Name::new(root)))
            .collect();
        facts.retain_roots(|root| !rejected.contains(root));
        Some(facts)
    }

    pub fn infer_all(&mut self) {
        self.infer_all_inner(true);
    }

    pub(super) fn infer_all_without_definite_init(&mut self) {
        self.infer_all_inner(false);
    }

    pub(super) fn infer_all_inner(&mut self, check_definite_init: bool) {
        let _p = tracing::debug_span!("infer_all").entered();

        let ordinary = self.infers_ordinary_body();
        let module = hir_def::ModuleId::new(self.context_file_id);
        self.structure_shapes = if !crate::structure_keys::body_constructs_structure(&self.body)
            && !(ordinary
                && crate::structure_returns::body_reads_returned_structure(
                    self.db, module, &self.body,
                )) {
            // No `Новый Структура` in this body and no local holding one a function returned → no
            // tracked root → skip collection and the Stage-2 forwarder entirely (keeps the feature
            // off the hot path for most bodies).
            FxHashMap::default()
        } else {
            use crate::structure_keys::{collect_structure_shapes, SeedRoots};
            // Stage 2 interprocedural forwarding is ordinary-modules only — effective
            // (`&ИзменениеИКонтроль`) and weaving inference use separate symbol contexts and are
            // out of scope, so no forwarder is built there (byte-identical Stage-1 behaviour).
            if ordinary {
                let resolver = self.get_resolver();
                // Callee summaries come from the memoised (acyclic) query, so reading them here does
                // not couple inference's fixpoint with a second one.
                let summarize = |mid: hir_def::MethodId| {
                    crate::structure_param_keys::structure_param_keys_query(
                        self.db,
                        hir_def::MethodIdInput::new(self.db, mid),
                    )
                    .clone()
                };
                let forwarder = crate::structure_param_keys::Forwarder::new(
                    self.db,
                    &resolver,
                    module,
                    &self.body,
                    self.body_env,
                    &summarize,
                );
                collect_structure_shapes(&self.body, SeedRoots::NewLiterals, Some(&forwarder))
            } else {
                collect_structure_shapes(&self.body, SeedRoots::NewLiterals, None)
            }
        };

        self.drop_returned_structures_owned_outside_body();

        self.map_key_facts = self.collect_map_key_facts();

        self.seed_documented_structure_parameters();

        let stmts: Vec<StmtIdx> = self.body.body_stmts_typed().to_vec();
        self.infer_stmts(&stmts);

        // Not every expr belongs to a statement: a parameter's default value
        // hangs off its binding, so the statement walk never reaches it. Such
        // exprs are typed here for the IDE layer (hover/goto resolve through
        // the source map), but they carry no execution context: statement-level
        // `#Если` narrowing never saw them, so an environment verdict from
        // this sweep would double or contradict the one issued during the
        // walk. An empty body mask disables every environment check.
        let walk_env =
            std::mem::replace(&mut self.body_env, hir_def::execution_env::EnvFlags::EMPTY);
        let expr_ids: Vec<ExprId> = self.body.exprs_iter().map(|(id, _)| id).collect();
        for expr_id in expr_ids {
            self.infer_expr(expr_id);
        }
        self.body_env = walk_env;
        if check_definite_init {
            self.check_definite_init();
            self.check_lock_for_update_without_totals_splitting();
        }

        debug!(
            "inferred {} expression types, {} var types, {} diagnostics",
            self.expr_types.len(),
            self.var_types.len(),
            self.diagnostics.len()
        );
    }

    /// Sound fast path for [`infer_owner_for_notify`]: resolves static callback
    /// constructors directly without running [`Self::infer_all`] whenever every
    /// candidate has a single constructor overload (or syntax fallback) and every
    /// receiver argument is a bare name that cannot be bound, assigned, or written
    /// by any statement in this body.
    ///
    /// Returns `false` (leaving `self` untouched) whenever any candidate needs
    /// full-body flow/type inference (dynamic array constructors, non-bare
    /// receivers, local/parameter/assigned receivers, recovered expressions, or
    /// multi-overload constructors).
    pub(super) fn try_infer_notify_candidates_fast(&mut self, candidate_exprs: &[ExprId]) -> bool {
        if candidate_exprs.is_empty() {
            return false;
        }
        let wanted: FxHashSet<ExprId> = candidate_exprs.iter().copied().collect();
        let mut enclosing: FxHashMap<ExprId, StmtId> = FxHashMap::default();
        find_enclosing_stmts_for_targets(
            &self.body,
            self.body.body_stmts_typed(),
            &wanted,
            &mut enclosing,
        );

        let platform = bsl_platform::PlatformDataInner::instance();
        let mut prepared = Vec::with_capacity(candidate_exprs.len());
        let mut property_out_targets: Option<FxHashSet<NormName>> = None;
        let mut needs_doc_params = false;

        for &ctor_expr in candidate_exprs {
            if self.body.is_recovered(ctor_expr) {
                return false;
            }
            let Some(&enclosing_stmt) = enclosing.get(&ctor_expr) else {
                return false;
            };
            let Expr::New { type_name: Some(name), args } = self.body.expr(ctor_expr) else {
                return false;
            };
            let name = name.clone();
            let args: Vec<ExprIdx> = args.to_vec();
            let platform_type = platform.get_type(name.as_str());
            let environment = platform_type.map_or(hir_def::execution_env::EnvFlags::ALL, |pt| {
                hir_def::execution_env::EnvFlags::from_platform_context(pt.context.as_ref())
            });

            let ctors = platform.get_constructors(name.as_str());
            let (binding, slots) = if !ctors.is_empty() {
                let Ok(mut candidates) =
                    builtin::candidates::constructor_candidates(self.db, &ctors, environment)
                else {
                    return false;
                };
                let min_platform = self.effective_min_platform();
                if let Some(minimum) = min_platform {
                    candidates.lower_to_platform(minimum);
                }
                // With a single constructor overload, `callback_arguments_for_binding_with_budget`
                // accepts `Unique` and `Rejected(Type)` identically and only rejects `Arity` /
                // `NoCandidates` — so unknown argument types yield the exact same binding verdict.
                if candidates.as_slice().len() != 1 {
                    return false;
                }
                let arg_ids: Vec<ExprId> = args.iter().copied().map(ExprId::from_idx).collect();
                let unknown = self.db.unknown();
                let argument_types = vec![unknown; arg_ids.len()];
                let projection =
                    crate::call_binding::resolve_binding(self.db, candidates, &argument_types);
                let slots =
                    bsl_platform::callback_description_slots_for_parameters(&ctors[0].parameters)
                        .unwrap_or_else(bsl_platform::bundled_callback_description_slots);
                let binding = CallArgBinding {
                    owner: self.owner,
                    call_expr: ctor_expr,
                    args: arg_ids,
                    candidate: projection.semantic,
                    in_dead_branch: !self.body_stmt_scopes.contains_key(&enclosing_stmt),
                    min_platform,
                };
                (Some(binding), slots)
            } else {
                (None, bsl_platform::bundled_callback_description_slots())
            };

            let mut receivers = Vec::with_capacity(2);
            for slot_idx in [slots.receiver, slots.error_receiver] {
                let Some(&arg_idx) = args.get(slot_idx) else { continue };
                let recv_expr_id = ExprId::from_idx(arg_idx);
                let Expr::Path(recv_name) = self.body.expr(recv_expr_id) else {
                    return false;
                };
                let flow_key = NormName::intern(recv_name.as_str());
                if self.body_binding_stmts.contains_key(&flow_key)
                    || self.assignment_target_names.contains(&flow_key)
                    || self.body_assignment_stmts.contains_key(&flow_key)
                {
                    return false;
                }
                if self.body_declares_binding(recv_name) {
                    let is_param = self.body.params().any(|binding| {
                        NormName::intern(self.body.binding(binding).name.as_str()) == flow_key
                    });
                    if !is_param {
                        return false;
                    }
                    let outs = property_out_targets
                        .get_or_insert_with(|| collect_property_out_targets(&self.body));
                    if outs.contains(&flow_key) {
                        return false;
                    }
                    needs_doc_params = true;
                } else if !is_self_name(&recv_name.as_str().fold_lower()) {
                    let outs = property_out_targets
                        .get_or_insert_with(|| collect_property_out_targets(&self.body));
                    if outs.contains(&flow_key) {
                        return false;
                    }
                }
                receivers.push((recv_expr_id, recv_name.clone()));
            }

            prepared.push((ctor_expr, enclosing_stmt, name, environment, binding, receivers));
        }

        // All candidates qualified — commit exact `dead_stmts`, constructor environments,
        // call bindings, and bare receiver resolutions.
        if needs_doc_params {
            self.seed_documented_structure_parameters();
        }
        collect_dead_stmts_in_order(
            &self.body,
            self.body.body_stmts_typed(),
            &self.body_stmt_scopes,
            &mut self.dead_stmts,
        );

        let orig_body_env = self.body_env;
        let orig_possible_env = self.possible_env;
        let orig_in_dead_branch = self.in_dead_branch;

        for (ctor_expr, enclosing_stmt, name, environment, binding, receivers) in prepared {
            if let Some(scope) = self.body_stmt_scopes.get(&enclosing_stmt).copied() {
                self.body_env = scope.definite;
                self.possible_env =
                    scope.possible.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY);
                self.in_dead_branch = false;
            } else {
                self.body_env = hir_def::execution_env::EnvFlags::EMPTY;
                self.possible_env = hir_def::execution_env::EnvFlags::EMPTY;
                self.in_dead_branch = true;
            }
            self.record_notify_constructor_environment(ctor_expr, name.as_str(), environment);
            if let Some(binding) = binding {
                self.call_arg_bindings.push(binding);
            }
            for (recv_expr_id, recv_name) in receivers {
                let resolution =
                    self.resolve_bare_name(&recv_name, recv_expr_id, BareNameUse::ReadValue);
                match &resolution {
                    BareNameResolution::Resolved { ty, origin, .. } => {
                        self.bare_name_resolutions.insert(recv_expr_id, (*origin, *ty));
                    }
                    BareNameResolution::Indeterminate { .. } => {
                        self.indeterminate_bare_reads.insert(recv_expr_id);
                    }
                    BareNameResolution::Absent => {}
                }
            }
        }

        self.body_env = orig_body_env;
        self.possible_env = orig_possible_env;
        self.in_dead_branch = orig_in_dead_branch;
        true
    }
}
