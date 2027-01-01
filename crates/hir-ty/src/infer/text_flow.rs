use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NotifyConstructorEnvironment {
    pub(super) definite: hir_def::execution_env::EnvFlags,
    pub(super) possible: hir_def::execution_env::EnvFlags,
    pub(super) available: hir_def::execution_env::EnvFlags,
}

impl NotifyConstructorEnvironment {
    pub(crate) fn registration_envs(
        self,
    ) -> (hir_def::execution_env::EnvFlags, hir_def::execution_env::EnvFlags) {
        let definite = self.definite & self.available;
        let possible = if self.definite.is_empty() && self.possible.is_empty() {
            self.available
        } else {
            self.possible & self.available
        };
        (definite, possible)
    }

    pub(crate) fn may_be_available(self) -> bool {
        self.definite.intersects(self.available)
            || self.possible.intersects(self.available)
            // Empty body masks mean unknown, unless the constructor itself is unavailable.
            || self.definite.is_empty()
                && self.possible.is_empty()
                && !self.available.is_empty()
    }
}

// Keep the infobase mode fixed from the enclosing declarations through
// the body and its calls, even when both modes share one dataflow solve.
pub(super) type ModeMasks = [hir_def::execution_env::EnvFlags; 2];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextFlow {
    /// Bare assignment targets whose storage is private to this invocation.
    pub(crate) local_writes: FxHashSet<ExprId>,
    /// Bare assignment targets that hit a visible global export in scope.
    pub(crate) visible_export_writes: FxHashSet<ExprId>,
    pub(crate) torn_exports: Box<[NormName]>,
    pub(crate) shadow_facts: crate::static_string::CallShadowFacts,
    pub(crate) environments: Option<ModeMasks>,
    pub(crate) mobile: u8,
    pub(super) context_file: Option<FileId>,
    pub(super) paired_base: Option<hir_def::ModuleId>,
    pub(super) proceed_base: Option<hir_def::MethodId>,
}

#[derive(Default)]
pub(crate) struct TextCompilation {
    pub(crate) environments: ModeMasks,
    pub(crate) mobile: u8,
    pub(crate) choices: FxHashMap<hir_def::LocalRange, bool>,
    pub(crate) excluded: FxHashSet<StmtId>,
    pub(crate) declared_writes: FxHashSet<ExprId>,
    pub(super) base_local_names: Arc<FxHashSet<NormName>>,
    pub(super) declared_local_names: FxHashSet<NormName>,
}

pub(crate) fn torn_method_names(db: &dyn HirDatabase, file: FileId) -> &FxHashSet<NormName> {
    hir_def::module_interface::torn_method_names_query(db, base_db::FileIdInput::new(db, file))
}

pub(super) fn local_write_names(body: &Body, writes: &FxHashSet<ExprId>) -> FxHashSet<NormName> {
    writes
        .iter()
        .filter_map(|&id| match body.expr(id) {
            Expr::Path(name) => Some(NormName::intern(name.as_str())),
            _ => None,
        })
        .collect()
}

pub(super) fn non_val_param_names(body: &Body) -> FxHashSet<NormName> {
    body.params()
        .filter_map(|id| {
            let binding = body.binding(id);
            (!binding.is_val).then(|| NormName::intern(binding.name.as_str()))
        })
        .collect()
}

pub(crate) fn is_non_val_param(body: &Body, name: &str) -> bool {
    let target = NormName::intern(name);
    body.params().any(|id| {
        let binding = body.binding(id);
        !binding.is_val && NormName::intern(binding.name.as_str()) == target
    })
}

pub(super) fn implicit_local_names(
    body: &Body,
    locals: &FxHashMap<String, ImplicitLocalInfo>,
    non_val_params: &FxHashSet<NormName>,
) -> FxHashSet<NormName> {
    let mut names = FxHashSet::default();
    for info in locals.values() {
        names.insert(NormName::intern(info.name.as_str()));
        for assignment in &info.assignments {
            if let Expr::Path(name) = body.expr(assignment.target) {
                names.insert(NormName::intern(name.as_str()));
            }
        }
    }
    names.retain(|name| !non_val_params.contains(name));
    names
}

pub(crate) fn unscoped_local_names(
    body: &Body,
    locals: &FxHashMap<String, ImplicitLocalInfo>,
) -> FxHashSet<NormName> {
    let non_val_params = non_val_param_names(body);
    let mut names = implicit_local_names(body, locals, &non_val_params);
    names.extend(body.bindings_iter().filter_map(|(_, binding)| {
        let name = NormName::intern(binding.name.as_str());
        (!non_val_params.contains(&name)).then_some(name)
    }));
    names
}

impl TextFlow {
    pub(crate) fn torn_methods(&self, db: &dyn HirDatabase) -> FxHashSet<NormName> {
        self.context_file
            .into_iter()
            .chain(self.paired_base.map(|base| base.file_id))
            .flat_map(|file| torn_method_names(db, file).iter().copied())
            .chain(self.torn_exports.iter().copied())
            .collect()
    }

    // Decisions in separate directives are correlated by the environment.
    // Share a solve between environments that select the same paths.
    pub(crate) fn compilations(
        &self,
        body: &Body,
        owner: DefWithBodyId,
        implicit_locals: &FxHashMap<String, ImplicitLocalInfo>,
    ) -> Vec<TextCompilation> {
        if self.environments.is_some_and(|env| env.iter().all(|e| e.is_empty())) && self.mobile == 0
        {
            return Vec::new();
        }
        let non_val_params = non_val_param_names(body);
        let mut base = local_write_names(body, &self.local_writes);
        base.extend(implicit_local_names(body, implicit_locals, &non_val_params));
        base.retain(|name| !non_val_params.contains(name));
        let base_local_names = Arc::new(base);
        if !body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::PreprocIf(_))) {
            return vec![TextCompilation {
                environments: self.environments.unwrap_or_default(),
                mobile: if self.environments.is_some() { self.mobile } else { 0 },
                base_local_names,
                ..Default::default()
            }];
        }
        let mut result: Vec<TextCompilation> = Vec::new();
        let environments = self.environments.unwrap_or_default();
        let desktop_modes = environments
            .into_iter()
            .enumerate()
            .flat_map(|(mode, mask)| mask.iter().map(move |env| (Some((mode, env)), 0u8)));
        let mobile_modes = hir_def::execution_env::MOBILE_RUNTIMES
            .into_iter()
            .filter(|&(bit, _)| self.environments.is_some() && (self.mobile & bit) != 0)
            .map(|(bit, _)| (None, bit));
        let unknown = self.environments.is_none().then_some((None, 0u8));
        for (desktop, mobile) in desktop_modes.chain(mobile_modes).chain(unknown) {
            let (mode, env) = desktop.unwrap_or((0, Default::default()));
            let mut scopes = BodyCompileScopes {
                server_mode: desktop.map(|(m, _)| m == 1),
                preproc_choices: Some(FxHashMap::default()),
                ..Default::default()
            };
            let (st, sf) = hir_def::execution_env::initial_server_mode_envs(env);
            collect_body_compile_scopes(
                body,
                body.body_stmts_typed(),
                PreprocBranchState {
                    definite: env,
                    possible: env,
                    possible_known: self.environments.is_some(),
                    server_true: st,
                    server_false: sf,
                    definite_mobile: mobile,
                    mobile,
                    in_dead_branch: false,
                    in_dead_mode: false,
                },
                &mut scopes,
            );
            let choices = scopes.preproc_choices.unwrap_or_default();
            if let Some(compilation) = result.iter_mut().find(|c| c.choices == choices) {
                if desktop.is_some() {
                    compilation.environments[mode] = compilation.environments[mode] | env;
                }
                compilation.mobile |= mobile;
                continue;
            }
            let excluded = body
                .stmts_iter()
                .filter_map(|(id, _)| (!scopes.statements.contains_key(&id)).then_some(id))
                .collect();
            // A conditional declaration owns the name only where the
            // declaration itself is guaranteed, not wherever it may occur.
            let mut declared_writes = FxHashSet::default();
            if matches!(owner, DefWithBodyId::Method(_)) && (!env.is_empty() || mobile != 0) {
                for (key, bindings) in scopes.bindings {
                    if !bindings.iter().any(|&stmt| {
                        matches!(body.stmt(stmt), Stmt::VarDecl { .. })
                            && scopes.statements.get(&stmt).is_some_and(|scope| {
                                if mobile != 0 {
                                    (scope.definite_mobile & mobile) == mobile
                                } else {
                                    scope.definite.contains(env)
                                }
                            })
                    }) {
                        continue;
                    }
                    if let Some(assignments) = scopes.assignments.get(&key) {
                        for &stmt in assignments {
                            if let Stmt::Assign { target, .. } = body.stmt(stmt) {
                                declared_writes.insert(ExprId::from_idx(*target));
                            }
                        }
                    }
                }
            }
            let mut declared_local_names = local_write_names(body, &declared_writes);
            declared_local_names.retain(|name| !non_val_params.contains(name));
            let mut environments = ModeMasks::default();
            environments[mode] = env;
            result.push(TextCompilation {
                environments,
                mobile,
                choices,
                excluded,
                declared_writes,
                base_local_names: Arc::clone(&base_local_names),
                declared_local_names,
            });
        }
        result
    }

    pub(crate) fn unscoped_compilation(
        &self,
        body: &Body,
        implicit_locals: &FxHashMap<String, ImplicitLocalInfo>,
    ) -> TextCompilation {
        let non_val_params = non_val_param_names(body);
        let mut base = unscoped_local_names(body, implicit_locals);
        base.extend(local_write_names(body, &self.local_writes));
        base.retain(|name| !non_val_params.contains(name));
        TextCompilation { base_local_names: Arc::new(base), ..Default::default() }
    }

    // A user candidate identifies one declaration, not necessarily the one
    // compiled here. All applicable variants must attest a copy. A direct
    // call within a client cannot enter another client's implementation.
    pub(crate) fn user_passing(
        &self,
        db: &dyn HirDatabase,
        compilation: &TextCompilation,
        method: hir_def::MethodId,
        position: usize,
    ) -> crate::possible_writes::Rebinding {
        use crate::possible_writes::Rebinding;
        use hir_def::execution_env::EnvFlags;

        if db.interface_method(method).is_none()
            || torn_method_names(db, method.module.file_id).contains(&method.local_id.name)
        {
            return Rebinding::Unattested;
        }
        let local = self.context_file == Some(method.module.file_id)
            || self.paired_base == Some(method.module);
        let metadata = db.module_metadata(method.module);
        let local_remote = local
            && matches!(
                metadata.module_type,
                bsl_metadata::ModuleType::FormModule | bsl_metadata::ModuleType::CommandModule
            );
        let remote_callers = if local_remote {
            EnvFlags::ALL_CLIENTS
        } else if !local && metadata.common_module.as_ref().is_some_and(|cm| cm.is_server_call()) {
            EnvFlags::SERVER_CALL_CALLERS
        } else {
            EnvFlags::EMPTY
        };
        let mut copies = ModeMasks::default();
        let mut possible_copies = ModeMasks::default();
        let mut definite_writers = ModeMasks::default();
        let mut possible_writers = ModeMasks::default();
        let mut missing_variants = ModeMasks::default();
        let (mut copies_m, mut pos_copies_m, mut def_writers_m, mut pos_writers_m, mut missing_m) =
            (0u8, 0u8, 0u8, 0u8, 0u8);
        // Namesakes have contiguous ordinals. Reading those keys through the
        // first miss also observes a newly added variant without depending
        // on the whole interface of the target module.
        for ordinal in 0.. {
            let mut id = method;
            id.local_id.ordinal = ordinal;
            let Some(variant) = db.interface_method(id) else { break };
            if variant.preproc_contradiction {
                continue;
            }
            let possible = variant.preproc_env | variant.preproc_undecided;
            let target = if local && !local_remote {
                possible
            } else {
                crate::method_environment::possible_declaration_env(
                    db,
                    method.module.file_id,
                    &metadata,
                    Some(&variant),
                    &db.env_options_for_file(method.module.file_id),
                )
                .unwrap_or(possible)
            };
            let (def_m, pos_m) = form_self_members::method_all_runtime_modes(&metadata, &variant);
            match variant.params.get(position) {
                Some(param) if param.is_val => {
                    copies_m |= def_m.mobile;
                    pos_copies_m |= pos_m.mobile;
                    for mode in 0..2 {
                        copies[mode] =
                            copies[mode] | (variant.preproc_modes.definite[mode] & target);
                        possible_copies[mode] =
                            possible_copies[mode] | (variant.preproc_modes.possible[mode] & target);
                    }
                }
                Some(_) => {
                    def_writers_m |= def_m.mobile;
                    pos_writers_m |= pos_m.mobile;
                    for mode in 0..2 {
                        definite_writers[mode] = definite_writers[mode]
                            | (variant.preproc_modes.definite[mode] & target);
                        possible_writers[mode] = possible_writers[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                    }
                }
                None => {
                    missing_m |= pos_m.mobile;
                    pos_writers_m |= pos_m.mobile;
                    for mode in 0..2 {
                        missing_variants[mode] = missing_variants[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                        possible_writers[mode] = possible_writers[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                    }
                }
            }
        }
        if self.environments.is_none() {
            let writes = definite_writers.iter().any(|env| !env.is_empty()) || def_writers_m != 0;
            let copies_possible =
                possible_copies.iter().any(|env| !env.is_empty()) || pos_copies_m != 0;
            let has_missing = missing_variants.iter().any(|env| !env.is_empty()) || missing_m != 0;
            if writes
                && !copies_possible
                && !has_missing
                && copies.iter().all(|env| env.is_empty())
                && copies_m == 0
            {
                return Rebinding::Certain;
            }
            return if possible_writers.iter().all(|env| env.is_empty())
                && pos_writers_m == 0
                && (copies.iter().any(|env| !env.is_empty()) || copies_m != 0)
            {
                Rebinding::Cannot
            } else {
                Rebinding::Unattested
            };
        }
        let mut certain = true;
        let mut saw_caller = false;
        for (mode, caller) in compilation.environments.into_iter().enumerate() {
            if caller.is_empty() {
                continue;
            }
            saw_caller = true;
            if caller.intersects(possible_copies[mode]) || caller.intersects(missing_variants[mode])
            {
                certain = false;
                continue;
            }
            let missing = caller.without(definite_writers[mode]);
            if missing.is_empty() {
                continue;
            }
            if !remote_callers.contains(missing)
                || !definite_writers[mode].contains(EnvFlags::SERVER)
                || possible_copies[mode].intersects(EnvFlags::SERVER)
                || missing_variants[mode].intersects(EnvFlags::SERVER)
            {
                certain = false;
            }
        }
        if compilation.mobile != 0 {
            saw_caller = true;
            if (compilation.mobile & (pos_copies_m | missing_m)) != 0 {
                certain = false;
            } else {
                let missing = compilation.mobile & !def_writers_m;
                let mob_srv = hir_def::execution_env::MOBILE_SERVER;
                let remote_ok = missing == hir_def::execution_env::MOBILE_APP_CLIENT
                    && remote_callers.contains(EnvFlags::MOBILE_CLIENT)
                    && (def_writers_m & mob_srv) == mob_srv
                    && (pos_copies_m & mob_srv) == 0
                    && (missing_m & mob_srv) == 0;
                if missing != 0 && !remote_ok {
                    certain = false;
                }
            }
        }
        if saw_caller && certain {
            return Rebinding::Certain;
        }
        // A caller lacking a local implementation may reach the server,
        // never an unrelated client or external connection implementation.
        for (mode, caller) in compilation.environments.into_iter().enumerate() {
            if caller.intersects(possible_writers[mode]) {
                return Rebinding::Unattested;
            }
            let missing = caller.without(copies[mode]);
            if missing.is_empty() {
                continue;
            }
            if !remote_callers.contains(missing)
                || !copies[mode].contains(EnvFlags::SERVER)
                || possible_writers[mode].intersects(EnvFlags::SERVER)
            {
                return Rebinding::Unattested;
            }
        }
        if compilation.mobile != 0 {
            if (compilation.mobile & pos_writers_m) != 0 {
                return Rebinding::Unattested;
            }
            let missing = compilation.mobile & !copies_m;
            let mob_srv = hir_def::execution_env::MOBILE_SERVER;
            let remote_ok = missing == hir_def::execution_env::MOBILE_APP_CLIENT
                && remote_callers.contains(EnvFlags::MOBILE_CLIENT)
                && (copies_m & mob_srv) == mob_srv
                && (pos_writers_m & mob_srv) == 0;
            if missing != 0 && !remote_ok {
                return Rebinding::Unattested;
            }
        }
        if !saw_caller {
            return Rebinding::Unattested;
        }
        Rebinding::Cannot
    }

    pub(crate) fn proceed_passing(
        &self,
        db: &dyn HirDatabase,
        compilation: &TextCompilation,
        name: &Name,
        position: usize,
    ) -> Option<crate::possible_writes::Rebinding> {
        is_proceed_with_call_name(name).then(|| {
            self.proceed_base.map_or(crate::possible_writes::Rebinding::Unattested, |method| {
                self.user_passing(db, compilation, method, position)
            })
        })
    }
}
