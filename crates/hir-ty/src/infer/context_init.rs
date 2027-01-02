use super::*;

impl<'db> InferenceContext<'db> {
    /// Inference over a body the database does not memoise under `owner`, such
    /// as a synthetic one: its flow is built from the body itself.
    pub fn new(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        Self::new_impl(db, file_id, None, owner, Self::own_flow(owner, body), true)
    }

    pub(super) fn own_flow(owner: DefWithBodyId, body: &Arc<Body>) -> BodyFlow {
        BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)))
    }

    pub(super) fn new_impl(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        local_symbols: Option<Arc<ModuleInterface>>,
        owner: DefWithBodyId,
        flow: BodyFlow,
        with_body_env: bool,
    ) -> Self {
        let body = flow.body();
        let opts = db.env_options_for_file(file_id);
        let assignment_target_names = body
            .stmts_iter()
            .filter_map(|(_, stmt)| {
                let Stmt::Assign { target, .. } = stmt else { return None };
                let (_, name) = assignment_target_base(body, ExprId::from_idx(*target))?;
                Some(NormName::intern(name.as_str()))
            })
            .collect();
        let keep_possible_env = with_body_env
            || db.module_metadata(hir_def::ModuleId::new(file_id)).module_type
                == bsl_metadata::ModuleType::CommonModule;
        let (possible_env, initial_modes) = if !keep_possible_env {
            let (st, sf) = hir_def::execution_env::initial_server_mode_envs(
                hir_def::execution_env::EnvFlags::ALL,
            );
            let mobile =
                Self::owner_compilation_modes_for(db, file_id, local_symbols.as_deref(), owner)
                    .1
                    .mobile;
            (None, hir_def::execution_env::CompilationModes { desktop: [sf, st], mobile })
        } else {
            Self::owner_compilation_modes_for(db, file_id, local_symbols.as_deref(), owner)
        };
        let initial_st = initial_modes.desktop[1];
        let initial_sf = initial_modes.desktop[0];
        let initial_mobile = initial_modes.mobile;
        let body_env = if !with_body_env {
            hir_def::execution_env::EnvFlags::EMPTY
        } else {
            match owner {
                DefWithBodyId::Method(local_id) => crate::method_environment::effective_method_env(
                    db,
                    hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id },
                    &opts,
                ),
                DefWithBodyId::ModuleCode => {
                    let metadata = db.module_metadata(hir_def::ModuleId { file_id });
                    db.file_compilation_context(file_id).map_or_else(
                        || hir_def::execution_env::module_code_env(&metadata, &opts),
                        |context| context.module_environment(&metadata),
                    )
                }
            }
        };
        let initial_dead_branch =
            possible_env.is_some_and(|possible| possible.is_empty()) && initial_mobile == 0;
        let initial_dead_mode = initial_dead_branch
            || (with_body_env
                && initial_st.is_empty()
                && initial_sf.is_empty()
                && initial_mobile == 0);
        let initial_server_mode = match (initial_st.is_empty(), initial_sf.is_empty()) {
            (true, false) if with_body_env => Some(false),
            (false, true) if with_body_env => Some(true),
            _ => None,
        };
        let mut scopes =
            BodyCompileScopes { server_mode: initial_server_mode, ..Default::default() };
        collect_body_compile_scopes(
            body,
            body.body_stmts_typed(),
            PreprocBranchState {
                definite: body_env,
                possible: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
                possible_known: possible_env.is_some(),
                server_true: initial_st,
                server_false: initial_sf,
                definite_mobile: initial_mobile,
                mobile: initial_mobile,
                in_dead_branch: initial_dead_branch,
                in_dead_mode: initial_dead_mode,
            },
            &mut scopes,
        );
        let BodyCompileScopes {
            assignments: body_assignment_stmts,
            bindings: body_binding_stmts,
            statements: body_stmt_scopes,
            preproc_choices: _,
            server_mode: _,
            has_try: body_has_try,
        } = scopes;
        let dedup_scopes = |map: &FxHashMap<NormName, Vec<StmtId>>| {
            let mut out: FxHashMap<NormName, Vec<Option<CompileEnvScope>>> =
                FxHashMap::with_capacity_and_hasher(map.len(), Default::default());
            for (&name, stmts) in map {
                let mut unique = Vec::with_capacity(1);
                for stmt in stmts {
                    let scope = body_stmt_scopes.get(stmt).copied();
                    if !unique.contains(&scope) {
                        unique.push(scope);
                    }
                }
                out.insert(name, unique);
            }
            out
        };
        let body_assignment_scopes = dedup_scopes(&body_assignment_stmts);
        let body_binding_scopes = dedup_scopes(&body_binding_stmts);
        let param_names: FxHashSet<NormName> =
            body.params().map(|b| NormName::intern(body.binding(b).name.as_str())).collect();
        let body_binding_scope_stmts = body
            .stmts_iter()
            .flat_map(|(stmt_idx, stmt)| {
                let stmt_id = stmt_idx;
                if !body_stmt_scopes.contains_key(&stmt_id) {
                    return Vec::new();
                }
                let bindings: Vec<_> = match stmt {
                    Stmt::VarDecl { bindings } => {
                        bindings.iter().copied().map(BindingId::from_idx).collect()
                    }
                    Stmt::For { var, .. } | Stmt::ForEach { var, .. } => {
                        vec![BindingId::from_idx(*var)]
                    }
                    _ => Vec::new(),
                };
                bindings.into_iter().map(|binding| (binding, stmt_id)).collect()
            })
            .collect();
        Self {
            db,
            context_file_id: file_id,
            local_symbols,
            effective_extension: None,
            local_effective_returns: None,
            weaving_base: None,
            proceed_return: None,
            proceed_arity: None,
            owner,
            body: Arc::clone(body),
            flow,
            query_facts_deferred: false,
            module_variables_suspended: false,
            saw_lost_write_module_var: Cell::new(false),
            reaching_defs_deferred: false,
            reaching_defs_skipped: Cell::new(false),
            reaching_defs_work_remaining: Cell::new(0),
            reaching_defs_work_spent: Cell::new(0),
            reaching_defs_since_cancel: Cell::new(0),
            var_types: FxHashMap::default(),
            reset_vars: rustc_hash::FxHashSet::default(),
            branch_write_depth: 0,
            branch_write_log: Vec::new(),
            implicit_locals: FxHashMap::default(),
            assigned_var_names: rustc_hash::FxHashSet::default(),
            assignment_target_names,
            shadowed_root_names: FxHashMap::default(),
            binding_types: FxHashMap::default(),
            expr_types: FxHashMap::default(),
            notify_constructor_environments: FxHashMap::default(),
            routed_env: None,
            diagnostics: Vec::new(),
            loop_depth: 0,
            implicit_database_reads: rustc_hash::FxHashSet::default(),
            assignment_targets: rustc_hash::FxHashSet::default(),
            bare_name_verdicts: FxHashMap::default(),
            body_assignment_stmts,
            body_binding_stmts,
            body_assignment_scopes,
            body_binding_scopes,
            param_names,
            body_binding_scope_stmts,
            body_stmt_scopes,
            proceed_base: None,
            expr_enclosing_stmt: std::cell::OnceCell::new(),
            body_written_names: std::cell::OnceCell::new(),
            body_loop_vars: std::cell::OnceCell::new(),
            executable_stmt_reads: std::cell::OnceCell::new(),
            body_has_try,
            live_cfg_vertices: None,
            reaching_cfg_vertices: FxHashMap::default(),
            bare_name_resolutions: FxHashMap::default(),
            indeterminate_bare_reads: FxHashSet::default(),
            assignment_target_resolutions: FxHashMap::default(),
            rejected_assignment_targets: FxHashSet::default(),
            local_reads: FxHashSet::default(),
            calls_with_unread_target: rustc_hash::FxHashSet::default(),
            checked_receivers: FxHashMap::default(),
            call_arg_bindings: Vec::new(),
            return_expr_ids: Vec::new(),
            user_call_targets: FxHashMap::default(),
            platform_type_ctor_calls: FxHashSet::default(),
            body_env,
            checked_env: opts.checked_environments,
            in_uncompiled_branch: false,
            possible_env: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
            possible_env_known: possible_env.is_some(),
            possible_server_true: initial_st,
            possible_server_false: initial_sf,
            possible_mobile: initial_mobile,
            initial_server_mode,
            in_dead_branch: initial_dead_branch,
            in_dead_mode: initial_dead_mode,
            owner_is_dead: initial_dead_mode,
            uncompiled_stmts: Vec::new(),
            dead_stmts: Vec::new(),
            min_platform: db
                .min_platform_version()
                .and_then(|value| bsl_platform::PlatformVersion::parse_release(&value)),
            compat_mode: crate::compat_mode::effective_mode(
                db.compatibility_mode_for_file(file_id).as_deref(),
            ),
            global_exports: None,
            global_read_exports: None,
            torn_exports: Vec::new(),
            global_surface_partly_unknown: false,
            global_surface_incomplete: false,
            structure_shapes: FxHashMap::default(),
            map_key_facts: None,
            callee_module_env: FxHashMap::default(),
            local_callee_env: FxHashMap::default(),
            query_call_sites: Vec::new(),
            reading_bare_call_callee: false,
        }
    }

    /// Inference over a method's body; when `body` is the method's memoised
    /// body, its flow reads the method's memos.
    pub fn new_for_method(
        db: &'db dyn HirDatabase,
        method: MethodIdInput<'db>,
        body: &Arc<Body>,
    ) -> Self {
        let mid = method.method_id(db);
        let flow = BodyFlow::for_method(db, method, body);
        Self::new_impl(
            db,
            mid.module.file_id,
            None,
            DefWithBodyId::Method(mid.local_id),
            flow,
            true,
        )
    }

    /// Inference over the module-level code of `file_id`; when `body` is its
    /// memoised body, its flow reads the module-code memos.
    pub fn new_for_module_code(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        body: &Arc<Body>,
    ) -> Self {
        let flow = BodyFlow::for_module_code(db, file_id, body);
        Self::new_impl(db, file_id, None, DefWithBodyId::ModuleCode, flow, true)
    }

    /// Inference over an effective `&ИзменениеИКонтроль` module: local bodies/symbols come
    /// from the spliced effective text (`local_symbols`), while metadata and cross-module
    /// resolution use the compiling extension's context. Same-module declarations keep
    /// their original identities, with an extension fallback for its own helpers. Pass
    /// `None` for a body the extension does not compile.
    pub fn new_effective(
        db: &'db dyn HirDatabase,
        base_file_id: FileId,
        ext_file_id: Option<FileId>,
        local_symbols: Arc<ModuleInterface>,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        // The effective module is assembled from two files, and a directive
        // computed against the base file's item tree may belong to a woven
        // method rather than the one being inferred — disable availability
        // checks rather than misattribute them.
        let context_file_id = ext_file_id.unwrap_or(base_file_id);
        let mut ctx = Self::new_impl(
            db,
            context_file_id,
            Some(local_symbols),
            owner,
            Self::own_flow(owner, body),
            false,
        );
        ctx.effective_extension = ext_file_id.map(hir_def::ModuleId::new);
        ctx
    }

    /// Inference over an extension module's OWN bodies under *weaving* (`&Вместо` /
    /// `&Перед` / `&После`): `context_file_id` stays the extension file (configuration /
    /// metadata resolution must key on the ext file), while bare same-module lookups that
    /// miss in the extension's own symbols fall back to `base_module`. Identical to
    /// [`Self::new`] apart from that fallback, threaded through [`Self::get_resolver`].
    pub fn new_weaving(
        db: &'db dyn HirDatabase,
        ext_file_id: FileId,
        base_module: hir_def::ModuleId,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        // Form/object weaving and common-module interceptors (`&Перед`/`&После`/`&Вместо`)
        // inherit their effective environment from the intercepted base method; non-interceptor
        // procedures in an adopted common module keep the module's own flags and `#Если` regions.
        let with_body_env = Self::weaving_keeps_body_env(db, ext_file_id, owner);
        let mut ctx = Self::new_impl(
            db,
            ext_file_id,
            None,
            owner,
            Self::own_flow(owner, body),
            with_body_env,
        );
        ctx.weaving_base = Some(base_module);
        ctx
    }

    /// Second-pass effective inference: supply the effective return types of the module's
    /// own methods so bare same-module calls to changed methods resolve their *changed*
    /// body's return. See [`Self::local_effective_returns`].
    pub fn set_local_effective_returns(
        &mut self,
        returns: Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>>,
    ) {
        self.local_effective_returns = Some(returns);
    }

    /// Weaving inference of a `&Вместо` interceptor: supply the base method's return type so a
    /// bare `ПродолжитьВызов(...)` in this body types as the original method's result rather
    /// than the platform global's generic return. See [`Self::proceed_return`].
    pub fn set_proceed_return(&mut self, ty: TypeId) {
        self.proceed_return = Some(ty);
    }

    /// Weaving inference of a `&Вместо` interceptor: supply the base method's arity so a bare
    /// `ПродолжитьВызов(...)` in this body is validated as a call to that method (it re-enters
    /// it). See [`Self::proceed_arity`].
    pub fn set_proceed_arity(&mut self, required_count: usize, total_count: usize) {
        self.proceed_arity = Some((required_count, total_count));
    }

    pub fn finish(mut self) -> BodyInferenceResult {
        let notify_receiver_resolutions = self.finish_notify_receiver_resolutions();
        let notify_receiver_indeterminate = self.finish_notify_receiver_indeterminate();
        let form_data_metadata_calls = self.finish_form_data_metadata_calls();
        let shadow_facts = crate::static_string::CallShadowFacts::collect(
            &self.user_call_targets,
            &self.bare_name_resolutions,
        );
        let query_facts_incomplete = self.query_facts_deferred;
        let query_facts =
            if query_facts_incomplete { Default::default() } else { self.query_facts() };
        let (local_writes, visible_export_writes) = self.local_writes();
        let spreadsheet_style_constructors = if query_facts_incomplete {
            Box::default()
        } else {
            self.spreadsheet_style_constructors(&local_writes)
        };
        let open_result = self.returns_open_value();
        let open_result_calls =
            if query_facts_incomplete { Box::default() } else { self.finish_open_result_calls() };
        let open_arg_suppressions = if query_facts_incomplete {
            OpenArgSuppressions::default()
        } else {
            self.collect_open_arg_suppressions()
        };
        let reaching_defs_incomplete = self.reaching_defs_skipped.get();
        let reaching_defs_work_spent = self.reaching_defs_work_spent.get();
        if self.global_exports.is_none()
            && self
                .call_arg_bindings
                .iter()
                .any(|b| matches!(self.body.expr(b.call_expr), Expr::Path(_)))
        {
            self.global_export_map();
        }
        // Keep only shadow candidates for calls made by this body, not the
        // entire workspace's omitted headers in every inference result.
        if !self.torn_exports.is_empty() {
            let calls: FxHashSet<_> = self
                .call_arg_bindings
                .iter()
                .filter_map(|binding| {
                    let Expr::Path(name) = self.body.expr(binding.call_expr) else { return None };
                    Some(NormName::intern(name.as_str()))
                })
                .collect();
            self.torn_exports.retain(|name| calls.contains(name));
        }
        BodyInferenceResult {
            owner: self.owner,
            text_flow: TextFlow {
                local_writes,
                visible_export_writes,
                environments: self.text_environments(),
                mobile: self.routed_env.map_or(self.possible_mobile, |env| env.mobile),
                context_file: Some(self.context_file_id),
                paired_base: self.paired_base(),
                proceed_base: self.proceed_base,
                torn_exports: self.torn_exports.into_boxed_slice(),
                shadow_facts,
            },
            // `var_types` is `NormName`-keyed internally (the hot lookup path during
            // inference); the public result stays `String`-keyed for its many
            // consumers across crate boundaries, so materialise once here — a
            // single allocation per body, replacing a fold per lookup.
            var_types: self.var_types.iter().map(|(k, v)| (k.as_str().to_string(), *v)).collect(),
            implicit_locals: self.implicit_locals,
            binding_types: self.binding_types,
            expr_types: self.expr_types,
            notify_constructor_environments: self.notify_constructor_environments,
            notify_receiver_resolutions,
            notify_receiver_indeterminate,
            assignment_target_resolutions: self.assignment_target_resolutions,
            rejected_assignment_targets: self.rejected_assignment_targets,
            diagnostics: self.diagnostics,
            call_arg_bindings: self.call_arg_bindings,
            user_call_targets: self.user_call_targets,
            uncompiled_stmts: self.uncompiled_stmts,
            dead_stmts: self.dead_stmts,
            owner_is_dead: self.owner_is_dead,
            query_facts,
            query_facts_incomplete,
            reaching_defs_incomplete,
            reaching_defs_work_spent,
            return_expr_ids: self.return_expr_ids,
            form_data_metadata_calls,
            spreadsheet_style_constructors,
            open_result_calls,
            open_result,
            open_arg_suppressions,
            platform_type_ctor_calls: self.platform_type_ctor_calls,
        }
    }

    /// Defer query facts to a reader that owns the reaching-definitions budget.
    /// The finished result marks them incomplete, so no consumer may read the
    /// empty answer as a complete one.
    pub(super) fn defer_query_facts(&mut self) {
        self.query_facts_deferred = true;
    }

    /// Bound inference's reaching-definitions solves by the projection's shared
    /// allowance; the finished result records the work used and whether a solve stopped.
    pub(super) fn defer_reaching_definitions_with_limit(&mut self, work_limit: usize) {
        self.reaching_defs_deferred = true;
        self.reaching_defs_work_remaining.set(work_limit);
    }

    pub(super) fn account_reaching_defs_work(&mut self, spent: usize, incomplete: bool) {
        self.reaching_defs_work_spent
            .set(self.reaching_defs_work_spent.get().saturating_add(spent));
        if incomplete {
            self.reaching_defs_skipped.set(true);
        }
    }

    pub(super) fn executable_reaching_defs(
        &self,
    ) -> Option<Arc<dataflow::reaching_defs::ReachingDefsResult>> {
        if !self.reaching_defs_deferred {
            return self.flow.executable_reaching_defs(self.db);
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.executable_reaching_defs_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    pub(super) fn reaching_defs(&self) -> Option<Arc<dataflow::reaching_defs::ReachingDefsResult>> {
        if !self.reaching_defs_deferred {
            // The spliced body's IDs belong to neither physical file's memoised
            // flow, so an effective module solves over its own detached flow.
            if self.local_symbols.is_some() {
                return self.flow.reaching_defs(self.db);
            }
            let module = hir_def::ModuleId::new(self.context_file_id);
            return match self.owner {
                DefWithBodyId::Method(local_id) => self.db.method_reaching_definitions(
                    MethodIdInput::new(self.db, hir_def::MethodId { module, local_id }),
                ),
                DefWithBodyId::ModuleCode => {
                    self.db.module_code_reaching_definitions(self.context_file_id)
                }
            };
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.reaching_defs_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    pub(super) fn flow_cfg(&self) -> Option<Arc<cfg::ControlFlowGraph>> {
        if !self.reaching_defs_deferred {
            return Some(self.flow.cfg(self.db));
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.cfg_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    pub(super) fn finish_notify_receiver_indeterminate(&self) -> FxHashSet<ExprId> {
        self.indeterminate_bare_reads.clone()
    }

    pub(super) fn finish_notify_receiver_resolutions(
        &self,
    ) -> FxHashMap<ExprId, (BareNameOrigin, TypeId)> {
        self.bare_name_resolutions.clone()
    }
}
