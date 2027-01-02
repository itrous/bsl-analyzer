use super::*;

impl<'db> InferenceContext<'db> {
    pub(super) fn get_resolver(&self) -> Resolver {
        let module_id = hir_def::ModuleId { file_id: self.context_file_id };
        match &self.local_symbols {
            Some(symbols) => Resolver::with_builtins_and_workspace_effective(
                module_id,
                Arc::clone(symbols),
                self.effective_extension,
            ),
            None => match self.weaving_base {
                Some(base) => Resolver::with_builtins_and_workspace_weaving(module_id, base),
                None => Resolver::with_builtins_and_workspace(module_id),
            },
        }
    }

    pub(super) fn body_declares_binding(&self, name: &hir_def::Name) -> bool {
        let target = NormName::intern(name.as_str());
        self.body
            .bindings_iter()
            .any(|(_, binding)| NormName::intern(binding.name.as_str()) == target)
    }

    pub(super) fn enclosing_stmt_of(&self, expr: ExprId) -> Option<StmtId> {
        let index = self.expr_enclosing_stmt.get_or_init(|| self.body.build_enclosing_stmt_index());
        index.get(expr.into_raw().into_u32() as usize).copied().flatten()
    }

    fn compile_scope_at_expr(&self, expr: ExprId) -> CompileEnvScope {
        self.enclosing_stmt_of(expr)
            .and_then(|stmt| self.body_stmt_scopes.get(&stmt).copied())
            .unwrap_or_else(CompileEnvScope::unknown)
    }

    fn body_binding_applies_at_scope(&self, target: NormName, read_scope: CompileEnvScope) -> bool {
        if self.param_names.contains(&target) {
            return true;
        }
        self.body_binding_scopes.get(&target).is_some_and(|scopes| {
            scopes.iter().any(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        })
    }

    pub(super) fn body_binding_applies_at(&self, name: &Name, expr: ExprId) -> bool {
        let target = NormName::intern(name.as_str());
        if self.param_names.contains(&target) {
            return true;
        }
        let read_scope = self.compile_scope_at_expr(expr);
        self.body_binding_applies_at_scope(target, read_scope)
    }

    fn body_assignment_overlaps_at_scope(
        &self,
        target: NormName,
        read_scope: CompileEnvScope,
    ) -> bool {
        self.body_assignment_scopes.get(&target).is_some_and(|scopes| {
            scopes.iter().any(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        })
    }

    pub(super) fn body_local_assignment_applies_at(&mut self, name: &Name, expr: ExprId) -> bool {
        let target = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(expr);
        self.body_assignment_overlaps_at_scope(target, read_scope)
            && (is_self_name(&name.as_str().fold_lower())
                || self.assignment_can_declare_implicit_local_with_binding(
                    name,
                    self.body_binding_applies_at_scope(target, read_scope),
                ))
    }

    /// Whether a body binding or assignment owns this bare name at this read.
    /// Both value reads and method-call receivers use this verdict so a later
    /// assignment in a disjoint compile environment cannot shadow a global only
    /// for one inference path.
    pub(super) fn body_owns_bare_name_at(
        &mut self,
        name: &Name,
        expr: ExprId,
        usage: BareNameUse,
    ) -> BodyNameOwnership {
        let resolver = self.get_resolver();
        let name_lower = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(expr);
        let body_binding_shadows = self.body_binding_applies_at_scope(flow_key, read_scope);
        let scope_sensitive = self.body_assignment_scopes.get(&flow_key).is_some_and(|scopes| {
            scopes.iter().any(|opt| !opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        });
        let local_assignment_applies = self.body_assignment_overlaps_at_scope(flow_key, read_scope)
            && (is_self_name(&name_lower)
                || self.assignment_can_declare_implicit_local_with_binding(
                    name,
                    body_binding_shadows,
                ));
        let bodywide_local = local_assignment_applies
            && (is_self_name(&name_lower) || resolver.user_common_module_exists(self.db, name));
        let mut body_local_assignment_shadows = bodywide_local
            || (self.assigned_var_names.contains(&flow_key) && local_assignment_applies);
        if scope_sensitive
            && usage == BareNameUse::ReadValue
            && body_local_assignment_shadows
            && !bodywide_local
        {
            body_local_assignment_shadows = self.implicit_local_reaches(expr, name);
        }
        let assigned_in_body = body_binding_shadows || body_local_assignment_shadows;

        BodyNameOwnership {
            body_binding_shadows,
            scope_sensitive,
            assigned_in_body,
            bodywide_local,
        }
    }

    /// Whether assignment syntax for `name` may introduce an implicit local.
    /// Mirrors the exclusions in assignment inference so reaching definitions
    /// cannot turn a rejected write to a module/global property into a local.
    pub(super) fn assignment_can_declare_implicit_local(&mut self, name: &Name) -> bool {
        let body_binding = self.body_declares_binding(name);
        self.assignment_can_declare_implicit_local_with_binding(name, body_binding)
    }

    fn assignment_can_declare_implicit_local_at(&mut self, name: &Name, expr: ExprId) -> bool {
        let body_binding = self.body_binding_applies_at(name, expr);
        self.assignment_can_declare_implicit_local_with_binding(name, body_binding)
    }

    fn assignment_can_declare_implicit_local_with_binding(
        &mut self,
        name: &Name,
        body_binding: bool,
    ) -> bool {
        use hir_def::resolver::Resolution;

        let resolver = self.get_resolver();
        let resolved = resolver.resolve_name(self.db, name);
        if matches!(resolved, Some(Resolution::Variable(_))) {
            return false;
        }
        let declared_owner =
            matches!(resolved, Some(Resolution::Method(_) | Resolution::Variable(_)))
                || body_binding;
        if !declared_owner
            && !self.in_method_without_form_context()
            && crate::form_self::resolve_form_self_property(self.db, &resolver, name).is_some()
        {
            return false;
        }
        let is_manager_collection = bsl_metadata::MdoType::from_plural(name.as_str())
            .is_some_and(|mdo| mdo.manager_type_prefix().is_some());
        !is_manager_collection || self.manager_collection_shadowed(name)
    }

    pub(super) fn flow_local_type_at(&mut self, name: &Name, expr: ExprId) -> TypeId {
        let read_scope = self.compile_scope_at_expr(expr);
        let Some(definitions) = self.reaching_assignment_types(expr, name.as_str()) else {
            let target = NormName::intern(name.as_str());
            if let Some(ty) = self.body.params().find_map(|binding| {
                (NormName::intern(self.body.binding(binding).name.as_str()) == target)
                    .then(|| self.binding_types.get(&binding).copied())
                    .flatten()
            }) {
                return ty;
            }
            if let Some(ty) = self.body.bindings_iter().find_map(|(binding, local)| {
                (NormName::intern(local.name.as_str()) == target)
                    .then(|| {
                        let stmt = self.body_binding_scope_stmts.get(&binding)?;
                        self.body_stmt_scopes
                            .get(stmt)
                            .filter(|scope| scope.may_overlap(read_scope))?;
                        self.binding_types.get(&binding).copied()
                    })
                    .flatten()
            }) {
                return ty;
            }
            let assignments_are_compatible =
                self.body_assignment_scopes.get(&target).is_some_and(|scopes| {
                    !scopes.is_empty()
                        && scopes
                            .iter()
                            .all(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
                });
            return if assignments_are_compatible {
                self.var_types.get(&target).copied().unwrap_or_else(|| self.db.unknown())
            } else {
                self.db.unknown()
            };
        };
        let mut types = Vec::new();
        for definition in definitions {
            if definition.possible_write {
                types.push(self.db.unknown());
                continue;
            }
            if let Some(stmt) = definition.stmt {
                let Some(scope) = self.body_stmt_scopes.get(&stmt).copied() else {
                    continue;
                };
                if !scope.may_overlap(read_scope) {
                    continue;
                }
            }
            if let Some(binding) = definition.binding {
                match self.body_binding_scope_stmts.get(&binding) {
                    Some(stmt) => {
                        let Some(scope) = self.body_stmt_scopes.get(stmt).copied() else {
                            continue;
                        };
                        if !scope.may_overlap(read_scope) {
                            continue;
                        }
                    }
                    None if self.body.params().any(|param| param == binding) => {}
                    None => continue,
                }
            }
            types.push(definition.ty.unwrap_or_else(|| self.db.unknown()));
        }
        if types.is_empty() {
            self.db.unknown()
        } else {
            self.db.union(types)
        }
    }

    pub(super) fn refine_flow_local_type(
        &mut self,
        name: &Name,
        expr: ExprId,
        ty: TypeId,
    ) -> TypeId {
        if self.module_variables_suspended {
            return ty;
        }
        if crate::structure_returns::is_structure_or_structure_union(self.db, ty) {
            let key = name.as_str().fold_lower();
            if let Some(rich) = crate::structure_keys::materialize(
                self.db,
                &self.structure_shapes,
                &key,
                ty,
                |callee, method| self.confirms_returned_structure_callee(callee, method),
            ) {
                return rich;
            }
        }
        if crate::method_lookup::receiver_needs_refinement_id(self.db, ty) {
            if let Some(projections) = crate::query_text_dataflow::refine_query_at_use_site(
                self.db,
                self.context_file_id,
                self.owner,
                expr,
                name,
                &self.body,
            ) {
                return self.db.query(projections.iter().cloned().collect());
            }
        }
        ty
    }

    pub(super) fn paired_base(&self) -> Option<hir_def::ModuleId> {
        self.weaving_base.or_else(|| self.local_symbols.as_ref().map(|symbols| symbols.module_id()))
    }

    /// Flow typing an assignment does not establish ownership: another body
    /// can change an export, and two reference parameters may alias. Use the
    /// declaration visible at each write, not all bindings retained by lowering.
    pub(super) fn local_writes(&mut self) -> (FxHashSet<ExprId>, FxHashSet<ExprId>) {
        let mut writes = FxHashSet::default();
        let mut visible_export_writes = FxHashSet::default();
        if self.body_assignment_stmts.is_empty() {
            return (writes, visible_export_writes);
        }
        let resolver = self.get_resolver();
        let method = matches!(self.owner, DefWithBodyId::Method(_));
        // Splices and interceptors get the form context from their target,
        // even when a differently named extension method supplies the code.
        let physical_without_form = self.in_method_without_form_context();
        let without_form = self.routed_env.map_or(physical_without_form, |env| env.without_form)
            && self.db.module_metadata(hir_def::ModuleId::new(self.context_file_id)).module_type
                == bsl_metadata::ModuleType::FormModule;
        // A managed form's platform fields are open because the configuration
        // adds attributes. A loaded form lets us check those attributes and
        // the platform properties before using a recorded implicit assignment.
        let managed_form = crate::this_object::is_managed_form_module(self.db, &resolver);
        // A common form has no metadata owner through which the extension
        // could inherit its base attributes. Check both surfaces directly.
        let base_form = self
            .paired_base()
            .filter(|_| managed_form && !without_form)
            .map(|base| self.db.module_metadata(base));
        if without_form || !self.implicit_locals.is_empty() {
            self.global_export_map();
        }
        // Distinct identifiers may lowercase to the same whole string. The
        // assignment targets, unlike the first spelling in a bucket, survive.
        let implicit_targets: FxHashSet<_> = self
            .implicit_locals
            .values()
            .flat_map(|info| info.assignments.iter().map(|assignment| assignment.target))
            .collect();
        let top_level: FxHashSet<_> = self
            .body
            .body_stmts()
            .filter(|&id| matches!(self.body.stmt(id), Stmt::VarDecl { .. }))
            .collect();
        for (&key, stmts) in &self.body_assignment_stmts {
            let param = self.param_names.contains(&key).then(|| {
                self.body
                    .params()
                    .map(|id| self.body.binding(id))
                    .any(|b| b.is_val && NormName::intern(b.name.as_str()) == key)
            });
            // A loop variable is a reaching definition, not a declaration
            // of storage. A module-level VarDecl is never private to a body.
            let bindings = self.body_binding_stmts.get(&key);
            let declared = bindings.is_some_and(|ids| ids.iter().any(|id| top_level.contains(id)));
            let name = Name::new(key.as_str());
            // A partially applicable binding can itself cause FlowLocal.
            // Check the receiver independently where a declaration may be absent.
            let masked_member = !declared
                && (bindings.is_some() || (self.routed_env.is_some() && physical_without_form))
                && !without_form
                && self.implicit_self_surface_has_bare_fields()
                && ((!managed_form
                    && self.implicit_self_surface_is_missing(MemberSurface::Fields))
                    || crate::this_object_attr::standard_member_presence_unknown(
                        self.db, &resolver, &name,
                    )
                    || crate::this_object_attr::resolve_this_object_member(
                        self.db, &resolver, &name,
                    )
                    .is_some()
                    || crate::this_object_attr::resolve_this_record_set_member(
                        self.db, &resolver, &name,
                    )
                    .is_some()
                    || crate::form_self::ordinary_form_surface_owns_name(
                        self.db, &resolver, &name,
                    )
                    || crate::form_self::resolve_form_self_property(self.db, &resolver, &name)
                        .is_some()
                    || crate::form_attr::resolve_form_attribute(self.db, &resolver, &name)
                        .is_some());
            let implicit = !masked_member
                && base_form.as_ref().is_none_or(|base| {
                    base.form
                        .as_ref()
                        .is_some_and(|form| form.find_attribute(name.as_str()).is_none())
                })
                && resolver.resolve_module_variable(self.db, &name).is_none();
            let export = self.global_read_exports.as_ref().and_then(|exports| exports.get(&key));
            for &stmt in stmts {
                let Some(scope) = self.body_stmt_scopes.get(&stmt) else { continue };
                let visible_export = export.is_some_and(|e| {
                    scope.possible.is_none_or(|env| e.availability.intersects(env))
                });
                let Stmt::Assign { target, .. } = self.body.stmt(stmt) else { continue };
                let target = ExprId::from_idx(*target);
                if visible_export
                    && !declared
                    && param.is_none()
                    && resolver.resolve_module_variable(self.db, &name).is_none()
                {
                    visible_export_writes.insert(target);
                }
                let local = match self.assignment_target_resolutions.get(&target) {
                    Some(BareNameResolution::Resolved {
                        origin: BareNameOrigin::FlowLocal,
                        ..
                    })
                    | Some(BareNameResolution::Absent) => true,
                    // A builtin occupies the call namespace, not a variable
                    // slot. Resolution stops there before looking at the form.
                    Some(BareNameResolution::Resolved {
                        origin: BareNameOrigin::Builtin, ..
                    }) => {
                        without_form
                            || (managed_form
                                && crate::form_self::resolve_form_self_property(
                                    self.db, &resolver, &name,
                                )
                                .is_none()
                                && crate::form_attr::resolve_form_attribute(
                                    self.db, &resolver, &name,
                                )
                                .is_none())
                    }
                    Some(BareNameResolution::Indeterminate { gaps }) => {
                        (without_form || managed_form)
                            && gaps.as_slice() == [BareNameGap::MissingImplicitReceiverSurface]
                    }
                    _ => false,
                };
                // A form property may have prevented implicit-local registration
                // in the physical extension, but cannot own a contextless write.
                let displaced_member = without_form
                    && matches!(
                        self.assignment_target_resolutions.get(&target),
                        Some(BareNameResolution::Resolved {
                            origin: BareNameOrigin::FormMember,
                            ..
                        })
                    );
                let owned_implicitly = implicit
                    && !visible_export
                    && (displaced_member || (local && implicit_targets.contains(&target)));
                if param.unwrap_or(if declared { method } else { owned_implicitly }) {
                    writes.insert(target);
                }
            }
        }
        (writes, visible_export_writes)
    }

    /// A name with an owner outside the body: a write to it does not create a
    /// local, so its value is not this body's to initialize.
    pub(super) fn owned_outside_body(&mut self, name: &Name) -> bool {
        !self.assignment_can_declare_implicit_local(name)
            || self.bare_global_claimed(name)
            || self.global_read_export(name).is_some()
            || is_self_name(&name.as_str().fold_lower())
    }

    /// Reports every local read that some executable path reaches with the
    /// variable unassigned. A body that may be missing statements or edges, or
    /// whose analysis did not converge, proves nothing and reports nothing.
    pub(super) fn check_definite_init(&mut self) {
        use dataflow::definite_init::analyze_definite_init;

        if self.local_reads.is_empty() || hir_def::body::events::hir_suppressed(&self.body) {
            return;
        }
        let body = Arc::clone(&self.body);
        let sources = definite_init::tracked_name_sources(
            &body,
            self.implicit_locals.values().map(|info| &info.name),
        );
        let names = sources.into_iter().filter(|name| !self.owned_outside_body(name)).collect();
        let tracked = definite_init::Tracked::new(&body, names);
        if tracked.width() == 0 {
            return;
        }
        let body_events = self.flow.events(self.db);
        let definite_init::Collected { events, during, mut candidates } =
            definite_init::collect(&body, &body_events, &tracked, &self.local_reads, &|arg| {
                declared_argument_passing_of(self.db, &self.call_arg_bindings, arg)
            });
        if candidates.is_empty()
            || (events.stmt.is_empty() && events.header.is_empty() && events.loop_var.is_empty())
        {
            return;
        }
        let Some(result) = analyze_definite_init(
            self.flow.cfg(self.db),
            (*body).clone(),
            Arc::new(events),
            dataflow::DEFAULT_MAX_ITERATIONS,
        ) else {
            return;
        };
        candidates.sort_by_key(|candidate| candidate.expr.into_raw().into_u32());
        for candidate in candidates {
            let unassigned = result
                .state_before(candidate.point)
                .is_some_and(|state| state.is_initialized(candidate.bit) == Some(false));
            if !unassigned
                || during.get(&candidate.point).is_some_and(|bits| bits.contains(&candidate.bit))
            {
                continue;
            }
            let Some(witness) = result.witness(candidate.point, candidate.bit) else {
                continue;
            };
            let path =
                definite_init::path_kind(&body, &result, &witness, candidate.owner, candidate.bit);
            self.push_inference_diagnostic(InferenceDiagnostic::UninitializedRead {
                expr: candidate.expr,
                name: candidate.name,
                path,
            });
        }
    }

    fn charge_deferred_cfg_walk(&self, cfg: &cfg::ControlFlowGraph) -> bool {
        if !self.reaching_defs_deferred {
            return true;
        }
        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let walk_work = cfg.vertex_count().saturating_add(cfg.edge_count()).max(1);
        let accepted = charge_deferred_reaching_defs(
            &self.reaching_defs_work_remaining,
            &self.reaching_defs_work_spent,
            &self.reaching_defs_since_cancel,
            walk_work,
            &mut cancel,
        );
        if !accepted {
            self.reaching_defs_skipped.set(true);
        }
        accepted
    }

    /// Whether a live assignment of `flow_key` in a compatible compile scope reaches `stmt_id`
    /// along executable CFG edges (including exception edges leaving protected statements of a
    /// `Попытка`).
    ///
    /// Plain reaching definitions do not cross possible-failure edges, and executable reaching
    /// definitions intentionally omit writes followed only by non-raising assignments so the
    /// value walk does not type a handler from a write whose value cannot reach it. Name
    /// declaration still holds whenever any live protected assignment precedes the handler.
    pub(super) fn handler_receives_write(
        &mut self,
        stmt_id: StmtId,
        flow_key: &NormName,
        reaching: &dataflow::reaching_defs::ReachingDefsResult,
        read_scope: CompileEnvScope,
    ) -> bool {
        if !self.body_has_try {
            return false;
        }
        let Some(assign_stmts) = self.body_assignment_stmts.get(flow_key) else {
            return false;
        };
        let mut compatible_blocks: Vec<cfg::NodeIndex> = assign_stmts
            .iter()
            .copied()
            .filter(|assign_stmt| {
                self.body_stmt_scopes
                    .get(assign_stmt)
                    .is_some_and(|scope| scope.may_overlap(read_scope))
            })
            .filter_map(|assign_stmt| reaching.block_of_stmt(assign_stmt))
            .collect();
        if compatible_blocks.is_empty() {
            return false;
        }
        let Some(read_block) = reaching.block_of_stmt(stmt_id) else {
            return false;
        };

        let mut cfg_opt: Option<Arc<cfg::ControlFlowGraph>> = None;
        if self.live_cfg_vertices.is_none() {
            let Some(cfg) = self.flow_cfg() else {
                return false;
            };
            if !self.charge_deferred_cfg_walk(&cfg) {
                return false;
            }
            let Some(start) = cfg.start() else {
                return false;
            };
            let live = cfg.reachable_vertices(start, |kind| kind.is_executable());
            self.live_cfg_vertices = Some(live);
            cfg_opt = Some(cfg);
        }

        let live = self.live_cfg_vertices.as_ref().expect("populated above");
        if !live.contains(&read_block) {
            return false;
        }
        compatible_blocks.retain(|block| live.contains(block));
        if compatible_blocks.is_empty() {
            return false;
        }

        if !self.reaching_cfg_vertices.contains_key(&read_block) {
            let cfg = match cfg_opt {
                Some(cfg) => cfg,
                None => match self.flow_cfg() {
                    Some(cfg) => cfg,
                    None => return false,
                },
            };
            if !self.charge_deferred_cfg_walk(&cfg) {
                return false;
            }
            let predecessors = cfg.reaching_vertices(read_block, |kind| kind.is_executable());
            self.reaching_cfg_vertices.insert(read_block, predecessors);
        }

        let predecessors = self.reaching_cfg_vertices.get(&read_block).expect("populated above");
        compatible_blocks.into_iter().any(|block| predecessors.contains(&block))
    }

    fn assignment_overlaps_scope(
        &self,
        def: &dataflow::reaching_defs::Definition,
        read_scope: CompileEnvScope,
    ) -> bool {
        matches!(
            def.def_site,
            dataflow::reaching_defs::DefSite::Assignment(stmt_raw)
                if self
                    .body_stmt_scopes
                    .get(&StmtId::from_raw(stmt_raw))
                    .is_some_and(|scope| scope.may_overlap(read_scope))
        )
    }

    /// Whether a compatible implicit assignment actually reaches this read.
    /// The assignment may carry `Unknown` and still establish local ownership.
    pub(super) fn implicit_local_reaches(&mut self, use_expr: ExprId, name: &Name) -> bool {
        if !self.assignment_can_declare_implicit_local_at(name, use_expr) {
            return false;
        }
        let key = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(use_expr);
        if let Some(stmt_id) = self.enclosing_stmt_of(use_expr) {
            if let Some(reaching) = self.reaching_defs() {
                if let Some(defs) = reaching.defs_for_var_at_stmt(name.as_str(), stmt_id) {
                    return defs.iter().any(|def| self.assignment_overlaps_scope(def, read_scope))
                        || self.handler_receives_write(stmt_id, &flow_key, &reaching, read_scope);
                }
            }
        }

        // Recovery/effective bodies may lack dataflow. Keep the sequential
        // fallback without allowing a write from a disjoint environment or a
        // later assignment to declare this read.
        let Some(info) = self.implicit_locals.get(&key) else {
            return false;
        };
        let use_index = use_expr.into_raw().into_u32();
        info.assignments.iter().any(|assignment| {
            assignment.target.into_raw().into_u32() < use_index
                && self
                    .enclosing_stmt_of(assignment.target)
                    .and_then(|stmt| self.body_stmt_scopes.get(&stmt))
                    .is_some_and(|scope| scope.may_overlap(read_scope))
        })
    }

    /// The type an enclosing `Если ТипЗнч(Х) = Тип("Т")` fixes for the receiver `Х` of a call
    /// inside its branch (or `<>` in the `Иначе`): exactly `Т`, whatever the definitions
    /// reaching the call say.
    ///
    /// Sequential inference types `Х` by its textually last assignment, which can be one the
    /// check rules out (`Х = ЭтотОбъект` before `Если ТипЗнч(Х) = Тип("ДанныеФормыСтруктура")`),
    /// and a method looked up on that stale type is reported missing. A `Т` nothing resolves
    /// is a gap in resolution, so the receiver is of no known type there rather than of the
    /// type from before the check.
    ///
    /// The fact is about the value that flowed into the `Если`: a definition made inside it, or
    /// one a call may have written unseen, is another value and leaves the receiver as typed.
    pub(super) fn type_checked_receiver(&mut self, receiver_expr: ExprId) -> Option<TypeId> {
        use crate::narrow::{checked_type_by_name, guard_var};

        if !self.db.type_narrowing_enabled()
            || self.in_dead_branch
            || self.in_dead_mode
            || self.body.is_await_expression(receiver_expr.to_idx())
        {
            return None;
        }
        let Expr::Path(name) = self.body.expr(receiver_expr) else {
            return None;
        };
        let name = name.clone();
        let use_stmt = self.enclosing_stmt_of(receiver_expr)?;
        // A guard whose callee a declaration takes over is that function's call, not a check.
        // Guards are walked from innermost `Если` to outermost, and within one `Если` from the
        // latest clause (`ИначеЕсли`) to the earliest (`Если`); the first guard whose value still
        // reaches the read without being overwritten wins.
        let guards = crate::narrow::branch_guards_for_stmt(&self.body, use_stmt);
        for same_if in guards.chunk_by(|a, b| a.if_stmt == b.if_stmt) {
            for branch in same_if.iter().rev() {
                if !guard_var(&branch.guard).eq_ignore_case(&name)
                    || branch.exact_type_name().is_none()
                    || self.any_call_name_shadowed(&branch.callees)
                {
                    continue;
                }
                if self.name_rewritten_within_branch(receiver_expr, &name, use_stmt, branch) {
                    continue;
                }
                let type_name = branch.exact_type_name()?;
                return Some(
                    checked_type_by_name(self.db, type_name).unwrap_or_else(|| self.db.unknown()),
                );
            }
        }
        None
    }

    /// Whether `name` is guaranteed to be shadowed by a parameter or local binding in every
    /// compilation mode that admits `read_scope`.
    pub(super) fn body_definitely_declares_binding_at(
        &self,
        name: &Name,
        read_scope: Option<CompileEnvScope>,
    ) -> bool {
        use hir_def::execution_env::EnvFlags;

        let key = NormName::intern(name.as_str());
        if self.param_names.contains(&key) {
            return true;
        }
        let Some(scopes) = self.body_binding_scopes.get(&key) else {
            return false;
        };
        let Some(rs) = read_scope else {
            return false;
        };
        if rs.server_true.is_empty() && rs.server_false.is_empty() {
            return false;
        }
        let mut covered_st = EnvFlags::EMPTY;
        let mut covered_sf = EnvFlags::EMPTY;
        for s in scopes.iter().flatten() {
            covered_st = covered_st | s.server_true;
            covered_sf = covered_sf | s.server_false;
        }
        rs.server_true.without(covered_st).is_empty()
            && rs.server_false.without(covered_sf).is_empty()
    }

    pub(super) fn live_body_declares_binding(&self, name: &Name) -> bool {
        let key = NormName::intern(name.as_str());
        self.param_names.contains(&key)
            || self
                .body_binding_scopes
                .get(&key)
                .is_some_and(|scopes| scopes.iter().any(Option::is_some))
    }
}
