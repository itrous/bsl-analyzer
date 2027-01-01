use super::*;

impl<'db> InferenceContext<'db> {
    /// Whether the value `name` holds at `read` may differ from the one the `Если` branch
    /// guard tested: a definition made after the guard reaches the read along an executable CFG
    /// path without re-testing the guard (direct assignment, loop-variable binding, call/Execute
    /// may-write, or — for a module variable — any call or `ЭтотОбъект.<name>` write that can
    /// mutate module state). Without a reaching-definitions solution or CFG region an absence of
    /// writes is unproven, so it answers true.
    pub(super) fn name_rewritten_within_branch(
        &mut self,
        read: ExprId,
        name: &Name,
        use_stmt: StmtId,
        branch: &crate::narrow::BranchGuard,
    ) -> bool {
        use dataflow::reaching_defs::{DefSite, WriteEventKind};
        use hir_def::body::events::EvalPoint;

        if hir_def::body::events::hir_suppressed(&self.body) {
            return true;
        }
        let read_scope = self.body_stmt_scopes.get(&use_stmt).copied();
        let stmt_may_coexist =
            |scopes: &FxHashMap<StmtId, CompileEnvScope>, stmt: StmtId| -> bool {
                let Some(write_scope) = scopes.get(&stmt).copied() else {
                    return false;
                };
                read_scope.map_or(!write_scope.dead_mode, |rs| write_scope.may_overlap(rs))
            };
        let target_norm = NormName::intern(name.as_str());
        let Some(defs) = self.executable_reaching_defs() else {
            return true;
        };
        let Some(cfg) = self.flow_cfg() else {
            return true;
        };
        let Some(region) =
            crate::narrow::GuardToReadRegion::compute(&self.body, &cfg, branch, read)
        else {
            return true;
        };
        let Some(mut pending) = crate::possible_writes::defs_reaching_read(
            &self.body,
            &defs,
            name.as_str(),
            read,
            use_stmt,
        ) else {
            return true;
        };
        let mut visited_non_rebinds: FxHashSet<StmtId> = FxHashSet::default();
        while let Some(def) = pending.pop() {
            let id = match def.def_site {
                DefSite::Assignment(stmt) => {
                    let stmt_id = StmtId::from_raw(stmt);
                    if !stmt_may_coexist(&self.body_stmt_scopes, stmt_id) {
                        continue;
                    }
                    if !region.stmt_can_precede_read(&cfg, stmt_id) {
                        continue;
                    }
                    let is_direct_rebind = matches!(
                        self.body.stmt(stmt_id),
                        Stmt::Assign { target, .. }
                            if matches!(self.body.expr_idx(*target), Expr::Path(_))
                                && !self
                                    .rejected_assignment_targets
                                    .contains(&ExprId::from_idx(*target))
                    );
                    if is_direct_rebind {
                        return true;
                    }
                    if matches!(
                        self.body.stmt(stmt_id),
                        Stmt::Assign { target, .. }
                            if matches!(self.body.expr_idx(*target), Expr::Index { .. })
                    ) {
                        // Indexed assignments are weak updates in reaching definitions, so
                        // prior definitions and call writes of the base name already reach here.
                        continue;
                    }
                    if visited_non_rebinds.insert(stmt_id) {
                        // Rejected targets still kill prior definitions of the base name in
                        // reaching definitions; walk through them to inspect the definitions
                        // and call writes that reached this statement.
                        let Some(prior) = defs.defs_for_var_at_stmt(name.as_str(), stmt_id) else {
                            return true;
                        };
                        pending.extend(prior);
                        pending.extend(
                            defs.possible_writes_at(EvalPoint::Stmt(stmt_id), name.as_str()),
                        );
                    }
                    continue;
                }
                DefSite::ForLoop(binding) | DefSite::ForEachLoop(binding) => {
                    let loop_stmt = self.body.stmts_iter().find_map(|(stmt_id, stmt)| match stmt {
                        Stmt::For { var, .. } | Stmt::ForEach { var, .. }
                            if BindingId::from_idx(*var) == binding =>
                        {
                            Some(stmt_id)
                        }
                        _ => None,
                    });
                    if loop_stmt.is_some_and(|s| !stmt_may_coexist(&self.body_stmt_scopes, s)) {
                        continue;
                    }
                    if region.loop_binding_in_region(&cfg, binding) {
                        return true;
                    }
                    continue;
                }
                DefSite::MayWrite(id) => id,
                _ => continue,
            };
            let Some(write) = defs.write(id) else {
                return true;
            };
            let write_stmt = match write.point {
                EvalPoint::Stmt(stmt) => Some(stmt),
                EvalPoint::Header(expr) => self.enclosing_stmt_of(expr),
            };
            if write_stmt.is_some_and(|s| !stmt_may_coexist(&self.body_stmt_scopes, s)) {
                continue;
            }
            let writes_after = match write.kind {
                WriteEventKind::Argument { call, .. } => {
                    region.call_can_precede_read(&self.body, &cfg, write.point, call, read)
                }
                WriteEventKind::Execute => match write.point {
                    EvalPoint::Stmt(stmt) => region.stmt_can_precede_read(&cfg, stmt),
                    EvalPoint::Header(_) => true,
                },
            };
            if !writes_after {
                continue;
            }
            let rebinding = crate::possible_writes::rebinding(
                self.db,
                &self.body,
                &self.call_arg_bindings,
                &defs,
                &def,
            );
            let rebinds = match rebinding {
                Some(crate::possible_writes::Rebinding::Cannot) => false,
                Some(crate::possible_writes::Rebinding::Certain) => true,
                Some(crate::possible_writes::Rebinding::Unattested) => {
                    // `self.call_arg_bindings` is populated in walk order, so a call in a later
                    // sibling argument or on a loop back-edge may not be bound yet; resolve its
                    // parameter passing directly before assuming it can rebind.
                    !matches!(
                        write.kind,
                        WriteEventKind::Argument { call, position, .. }
                            if self.unvisited_call_arg_passing(call, position as usize)
                                == Some(bsl_platform::ParamPassing::ByVal)
                    )
                }
                None => false,
            };
            if rebinds {
                return true;
            }
        }
        // A module-level `Перем` or application-module exported variable (even one sharing a name
        // with a platform built-in) can be mutated by any call or `Выполнить` along an executable
        // path between the guard and the read; a current-module `Перем` can also be written
        // through `ЭтотОбъект.<name>` or a local alias of `ЭтотОбъект`.
        let shadowed_by_local = self.body_definitely_declares_binding_at(name, read_scope);
        let is_own_module_var = !shadowed_by_local
            && self.get_resolver().resolve_module_variable(self.db, name).is_some();
        let is_app_global_var =
            !shadowed_by_local && !is_own_module_var && self.global_read_export(name).is_some();
        if is_own_module_var || is_app_global_var {
            for stmt_events in defs.events().stmts() {
                if !stmt_may_coexist(&self.body_stmt_scopes, stmt_events.stmt) {
                    continue;
                }
                if stmt_events.execute && region.stmt_can_precede_read(&cfg, stmt_events.stmt) {
                    return true;
                }
                if is_own_module_var {
                    if let Stmt::Assign { target, .. } = self.body.stmt(stmt_events.stmt) {
                        let self_write_base = classify_self_write_target(&self.body, *target)
                            .and_then(|(base, kind)| match kind {
                                SelfWriteTarget::Name(n) if n == target_norm => Some(base),
                                SelfWriteTarget::AnyDynamic => Some(base),
                                SelfWriteTarget::Name(_) => None,
                            });
                        if let Some(base) = self_write_base {
                            if region.stmt_can_precede_read(&cfg, stmt_events.stmt) {
                                let ruled_out = match self.body.expr_idx(base) {
                                    Expr::New { .. } | Expr::Literal(_) => true,
                                    Expr::Path(base_name) => defs
                                        .defs_for_var_at_stmt(base_name.as_str(), stmt_events.stmt)
                                        .is_some_and(|base_defs| {
                                            !base_defs.is_empty()
                                                && base_defs.iter().all(|d| {
                                                    let DefSite::Assignment(def_raw) = d.def_site
                                                    else {
                                                        return false;
                                                    };
                                                    let def_stmt = StmtId::from_raw(def_raw);
                                                    match self.body.stmt(def_stmt) {
                                                        Stmt::Assign {
                                                            target: def_target,
                                                            value,
                                                        } if matches!(
                                                            self.body.expr_idx(*def_target),
                                                            Expr::Path(_)
                                                        ) && !matches!(
                                                            self.body.expr_idx(*value),
                                                            Expr::Path(_)
                                                        ) =>
                                                        {
                                                            self.expr_types
                                                                .get(&ExprId::from_idx(*value))
                                                                .is_some_and(|&ty| {
                                                                    !type_may_be_module_self(
                                                                        self.db, ty,
                                                                    )
                                                                })
                                                        }
                                                        _ => false,
                                                    }
                                                })
                                        }),
                                    _ => false,
                                };
                                if !ruled_out {
                                    return true;
                                }
                            }
                        }
                    }
                }
                for root in &stmt_events.roots {
                    for c in &root.calls {
                        if region.call_can_precede_read(&self.body, &cfg, root.point, c.call, read)
                            && self.call_may_mutate_module_state(c.call)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Resolves the passing direction of `position`-th argument of a call that `infer_expr` has
    /// not visited yet (e.g. a later sibling argument or a call on a loop back-edge).
    fn unvisited_call_arg_passing(
        &mut self,
        call: ExprId,
        position: usize,
    ) -> Option<bsl_platform::ParamPassing> {
        let Expr::Call { callee, args } = self.body.expr(call) else {
            return None;
        };
        let arg_count = args.len();
        match self.body.expr_idx(*callee).clone() {
            Expr::Path(name) => {
                let reachable = self.find_reachable_local_methods(&name);
                if !reachable.is_empty() {
                    let all_by_val = reachable.iter().all(|method| {
                        user_param_passing(
                            self.db,
                            crate::call_resolution::UserMethodId::from(method.id),
                            position,
                        ) == Some(bsl_platform::ParamPassing::ByVal)
                    });
                    return if all_by_val {
                        Some(bsl_platform::ParamPassing::ByVal)
                    } else {
                        Some(bsl_platform::ParamPassing::ByRef)
                    };
                }
                let key = NormName::intern(name.as_str());
                let exports = self.global_export_map();
                if let Some(export) = exports.get(&key) {
                    if let [variant] = export.variants.as_slice() {
                        return user_param_passing(
                            self.db,
                            crate::call_resolution::UserMethodId::from(variant.method),
                            position,
                        );
                    }
                    return None;
                }
                if self.global_surface_partly_unknown
                    || self.implicit_self_surface_partly_unknown()
                    || self.bare_receiver_shadows_global_call(&name, arg_count)
                {
                    return None;
                }
                let sigs = builtin::builtin_functions().get(name.as_str())?;
                let callable = builtin::builtin_functions().callable_id(name.as_str())?;
                let mut seen_matching = false;
                for (ordinal, sig) in sigs.iter().enumerate() {
                    let max = sig.max_args().map(|m| m as usize);
                    if arg_count < sig.required_count() || max.is_some_and(|m| arg_count > m) {
                        continue;
                    }
                    seen_matching = true;
                    let call_sig = sig.to_call_signature(self.db, callable, ordinal);
                    if call_sig.params.get(position).and_then(|p| p.passing)
                        != Some(bsl_platform::ParamPassing::ByVal)
                    {
                        return None;
                    }
                }
                seen_matching.then_some(bsl_platform::ParamPassing::ByVal)
            }
            Expr::Field { base, field } => {
                let Expr::Path(mod_name) = self.body.expr_idx(base) else {
                    return None;
                };
                let mod_name = mod_name.clone();
                let key = NormName::intern(mod_name.as_str());
                // Only treat `mod_name` as a common module when nothing in the body, module,
                // global context, or implicit self surface can shadow it as a value receiver.
                let assigned_in_live_body = self
                    .body_assignment_scopes
                    .get(&key)
                    .is_some_and(|scopes| scopes.iter().any(|s| s.is_some()));
                if self.live_body_declares_binding(&mod_name)
                    || assigned_in_live_body
                    || self.get_resolver().resolve_module_variable(self.db, &mod_name).is_some()
                    || self.global_read_export(&mod_name).is_some()
                    || self.global_surface_partly_unknown
                    || self.implicit_self_surface_partly_unknown()
                    || is_self_name(&mod_name.as_str().fold_lower())
                    || bsl_platform::PlatformGlobalCatalog::instance()
                        .lookup(mod_name.as_str())
                        .is_some()
                {
                    return None;
                }
                let resolver = self.get_resolver();
                if self.implicit_self_surface_owns_name(&resolver, &mod_name)
                    || crate::form_self::resolve_form_self_property(self.db, &resolver, &mod_name)
                        .is_some()
                    || crate::form_items::resolve_ordinary_form_controls(
                        self.db, &resolver, &mod_name,
                    )
                    .is_some()
                    || crate::this_object_attr::standard_member_presence_unknown(
                        self.db, &resolver, &mod_name,
                    )
                {
                    return None;
                }
                let res = crate::method_resolution::resolve_qualified_call(
                    self.db, &mod_name, &field, &resolver,
                )
                .ok()?;
                user_param_passing(
                    self.db,
                    crate::call_resolution::UserMethodId::from(res.method_id),
                    position,
                )
            }
            _ => None,
        }
    }

    /// Whether the call whose callee is `callee` may yield a value of no known type: some user
    /// method it resolved to takes its type from its body, and the body returns such a value on
    /// some path. The type of the call says nothing of that value, so a receiver read from it is
    /// no closed receiver.
    pub(super) fn call_result_open(&self, callee: ExprId) -> bool {
        self.user_call_targets
            .get(&callee)
            .is_some_and(|targets| targets.iter().any(|method| self.method_result_open(*method)))
    }

    pub(super) fn method_result_open(&self, method_id: hir_def::MethodId) -> bool {
        match self.effective_local_entry(method_id) {
            Some(entry) => entry.open,
            None => crate::method_resolution::result_open_from_body(self.db, method_id),
        }
    }

    pub(super) fn is_expr_unknown(&self, expr: ExprId) -> bool {
        self.expr_types.get(&expr).is_none_or(|ty| self.is_unknown(*ty))
    }

    pub(super) fn is_dead_stmt(&self, stmt: StmtId) -> bool {
        self.dead_stmts.contains(&stmt)
            || self.body_stmt_scopes.get(&stmt).is_some_and(|scope| scope.dead_mode)
    }

    /// Whether the value of `expr` may be one of no known type, following the writes that reach
    /// a local, a copy of one, a member or an element read from the value, and the arms of a
    /// conditional expression.
    ///
    /// A call to a user method is as open as that method (and, for a member call, its receiver),
    /// whatever provisional type it carries during recursion: structural walking before checking
    /// `Unknown` keeps a provisional recursive `Unknown` in a local or member chain from latching
    /// `open_result = true`. With `untyped`, a leaf expression inference could not type counts as
    /// open too; without it only the result of an open call does, which is what a verdict about a
    /// typed receiver needs.
    // shortcut: uses Salsa-memoised non-executable `reaching_defs` (does not track Try/Except
    // exception edges, CFG-unreachable writes after jumps, post-loop reads, or partial `x[i] = v`
    // writes), upgrade in #1225 when an affordable executable-flow path is added.
    pub(super) fn value_may_be_open(
        &mut self,
        expr: ExprId,
        untyped: bool,
        member_read: bool,
        seen: &mut OpenWalk,
    ) -> bool {
        let key = (expr, untyped, member_read);
        let frame = match seen.enter(key) {
            Ok(frame) => frame,
            Err(cached) => return cached,
        };
        let open = self.value_may_be_open_inner(expr, untyped, member_read, seen);
        seen.leave(key, frame, open);
        open
    }

    fn value_may_be_open_inner(
        &mut self,
        expr: ExprId,
        untyped: bool,
        member_read: bool,
        seen: &mut OpenWalk,
    ) -> bool {
        let node = self.body.expr(expr).clone();
        match node {
            Expr::Call { callee, .. }
                if self.user_call_targets.contains_key(&ExprId::from_idx(callee)) =>
            {
                let callee_id = ExprId::from_idx(callee);
                if self.call_result_open(callee_id) {
                    return true;
                }
                match self.body.expr(callee_id).clone() {
                    Expr::Field { base, .. } => {
                        self.value_may_be_open(ExprId::from_idx(base), untyped, true, seen)
                    }
                    _ => false,
                }
            }
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                let base_id = ExprId::from_idx(base);
                self.value_may_be_open(base_id, untyped, true, seen)
                    || (untyped && !self.is_expr_unknown(base_id) && self.is_expr_unknown(expr))
            }
            Expr::MethodCall { receiver, .. } => {
                let recv_id = ExprId::from_idx(receiver);
                self.value_may_be_open(recv_id, untyped, true, seen)
                    || (untyped && !self.is_expr_unknown(recv_id) && self.is_expr_unknown(expr))
            }
            Expr::Call { callee, args } => match self.body.expr_idx(callee).clone() {
                Expr::Field { base, .. } => {
                    let base_id = ExprId::from_idx(base);
                    self.value_may_be_open(base_id, untyped, true, seen)
                        || (untyped && !self.is_expr_unknown(base_id) && self.is_expr_unknown(expr))
                }
                Expr::Path(name) if builtin::returns_first_argument_type(name.as_str()) => {
                    (untyped && self.is_expr_unknown(expr))
                        || args.first().is_some_and(|first| {
                            self.value_may_be_open(
                                ExprId::from_idx(*first),
                                untyped,
                                member_read,
                                seen,
                            )
                        })
                }
                _ => untyped && self.is_expr_unknown(expr),
            },
            Expr::Await { expr: inner } => {
                self.value_may_be_open(ExprId::from_idx(inner), untyped, member_read, seen)
            }
            Expr::UnaryOp {
                expr: inner,
                op: hir_def::hir::UnaryOp::Neg | hir_def::hir::UnaryOp::Plus,
            } => {
                (untyped && self.is_expr_unknown(expr))
                    || self.value_may_be_open(ExprId::from_idx(inner), untyped, member_read, seen)
            }
            Expr::BinaryOp { lhs, rhs, op: hir_def::hir::BinaryOp::Add } => {
                self.add_chain_may_be_open(expr, lhs, rhs, untyped, member_read, seen)
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op:
                    hir_def::hir::BinaryOp::Sub
                    | hir_def::hir::BinaryOp::Mul
                    | hir_def::hir::BinaryOp::Div
                    | hir_def::hir::BinaryOp::Mod,
            } => {
                (untyped && self.is_expr_unknown(expr))
                    || self.value_may_be_open(ExprId::from_idx(lhs), untyped, member_read, seen)
                    || self.value_may_be_open(ExprId::from_idx(rhs), untyped, member_read, seen)
            }
            Expr::Ternary { then_expr, else_expr, .. } => {
                let then_id = ExprId::from_idx(then_expr);
                let else_id = ExprId::from_idx(else_expr);
                self.value_may_be_open(then_id, untyped, member_read, seen)
                    || self.value_may_be_open(else_id, untyped, member_read, seen)
                    || (untyped
                        && !self.is_expr_unknown(then_id)
                        && !self.is_expr_unknown(else_id)
                        && self.is_expr_unknown(expr))
            }
            Expr::Path(name) => {
                if !untyped {
                    // Checking a container's runtime type (`Структура`, `Массив`, `Соответствие`)
                    // proves the container itself, not the types of its fields or elements.
                    let closes_checked = |checked: TypeId| {
                        !member_read
                            || !match self.db.lookup_type(checked) {
                                TypeKind::Structure(_)
                                | TypeKind::Array(_)
                                | TypeKind::Map(_)
                                | TypeKind::ValueList(_)
                                | TypeKind::ValueTable(_)
                                | TypeKind::ValueTableRow(_) => true,
                                TypeKind::PlatformObject(facet) => {
                                    crate::method_lookup::is_platform_name_str(
                                        facet.name.as_str(),
                                        "СтрокаТаблицыЗначений",
                                        "ValueTableRow",
                                    )
                                }
                                _ => false,
                            }
                    };
                    if self.checked_receivers.get(&expr).copied().is_some_and(closes_checked) {
                        return false;
                    }
                    if let Some(ty) = self.expr_types.get(&expr).copied() {
                        if self.type_checked_receiver(expr).is_some_and(|checked| {
                            closes_checked(checked)
                                && self.confirmed_by_type_check(ty, checked).is_some()
                        }) {
                            return false;
                        }
                    }
                }
                if !self.body_writes_name(&name) || self.reaching_defs_deferred {
                    return (untyped && self.is_expr_unknown(expr))
                        || self
                            .module_variable_types(&name, expr)
                            .is_some_and(|shared| shared.writes_lost);
                }
                let use_stmt = self.enclosing_stmt_of(expr);
                let defs = use_stmt.and_then(|stmt| {
                    use hir_def::body::events::EvalPoint;
                    let body_defs = self.reaching_defs()?;
                    let raw =
                        match body_defs.events().point_of(expr).unwrap_or(EvalPoint::Stmt(stmt)) {
                            EvalPoint::Header(header) => {
                                body_defs.defs_for_var_at_header(name.as_str(), header)?
                            }
                            EvalPoint::Stmt(_) => {
                                body_defs.defs_for_var_at_stmt(name.as_str(), stmt)?
                            }
                        };
                    Some(self.reaching_defs_of(raw))
                });
                let (Some(stmt), Some(mut defs)) = (use_stmt, defs) else {
                    return untyped && self.is_expr_unknown(expr);
                };
                if let LoopRebind::Inside(innermost) =
                    self.enclosing_loop_rebind(name.as_str(), stmt.to_idx())
                {
                    let covers = |s: StmtId| {
                        crate::narrow::stmt_covers_stmt(&self.body, innermost, s.to_idx())
                    };
                    let target_name = NormName::intern(name.as_str());
                    let overwritten_before_read = match self.body.stmt_idx(innermost) {
                        Stmt::ForEach { body, .. } | Stmt::For { body, .. } => {
                            self.overwritten_before_read_in_stmts(body, target_name, stmt.to_idx())
                        }
                        _ => false,
                    };
                    defs.retain(|def| def.possible_write || def.stmt.is_some_and(covers));
                    if !overwritten_before_read && !self.is_dead_stmt(StmtId::from_idx(innermost)) {
                        if let Stmt::ForEach { collection, .. } =
                            self.body.stmt_idx(innermost).clone()
                        {
                            let coll_id = ExprId::from_idx(collection);
                            if self.value_may_be_open(coll_id, untyped, true, seen) {
                                return true;
                            }
                            if untyped && !self.is_expr_unknown(coll_id) {
                                let coll_ty = self
                                    .expr_types
                                    .get(&coll_id)
                                    .copied()
                                    .unwrap_or_else(|| self.db.unknown());
                                let elem_known = self
                                    .register_records_element_ty(coll_id, coll_ty)
                                    .or_else(|| {
                                        crate::iteration_lookup::resolve_iter_element_ty(
                                            self.db, coll_ty,
                                        )
                                    })
                                    .is_some_and(|ty| !self.is_unknown(ty));
                                if !elem_known {
                                    return true;
                                }
                            }
                        }
                    }
                }
                defs.into_iter().any(|def| match def.stmt {
                    Some(stmt_id) => {
                        if self.is_dead_stmt(stmt_id) {
                            return false;
                        }
                        match self.body.stmt(stmt_id).clone() {
                            Stmt::Assign { value, .. } => self.value_may_be_open(
                                ExprId::from_idx(value),
                                untyped,
                                member_read,
                                seen,
                            ),
                            _ => false,
                        }
                    }
                    // A parameter or a declaration of no known type holds whatever the caller or
                    // the initializer gave; one that never got a value holds `Неопределено`.
                    None => {
                        untyped
                            && (def.possible_write
                                || (def.binding.is_some()
                                    && def.ty.is_none_or(|ty| self.is_unknown(ty))))
                    }
                })
            }
            _ => untyped && self.is_expr_unknown(expr),
        }
    }

    /// Whether `target_name` is unconditionally assigned in `stmts` (or in the nested branch
    /// covering `target_stmt`) before reaching `target_stmt` without a label intervening.
    fn overwritten_before_read_in_stmts(
        &self,
        stmts: &[StmtIdx],
        target_name: NormName,
        target_stmt: StmtIdx,
    ) -> bool {
        let mut overwritten = false;
        for &s in stmts {
            if s == target_stmt {
                return overwritten;
            }
            if crate::narrow::stmt_covers_stmt(&self.body, s, target_stmt) {
                if overwritten {
                    return true;
                }
                let nested: Option<&[StmtIdx]> = match self.body.stmt_idx(s) {
                    Stmt::If(if_stmt) => [&if_stmt.then_branch[..]]
                        .into_iter()
                        .chain(if_stmt.elsif_branches.iter().map(|(_, b)| &b[..]))
                        .chain(if_stmt.else_branch.as_deref())
                        .find(|b| {
                            b.iter().any(|&child| {
                                crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                            })
                        }),
                    Stmt::PreprocIf(pre) => [&pre.then_branch[..]]
                        .into_iter()
                        .chain(pre.elsif_branches.iter().map(|(_, _, b)| &b[..]))
                        .chain(pre.else_branch.as_deref())
                        .find(|b| {
                            b.iter().any(|&child| {
                                crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                            })
                        }),
                    Stmt::While { body, .. }
                    | Stmt::For { body, .. }
                    | Stmt::ForEach { body, .. } => Some(&body[..]),
                    Stmt::Try { body, except } => [&body[..], &except[..]].into_iter().find(|b| {
                        b.iter().any(|&child| {
                            crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                        })
                    }),
                    _ => None,
                };
                return nested.is_some_and(|branch| {
                    self.overwritten_before_read_in_stmts(branch, target_name, target_stmt)
                });
            }
            if matches!(self.body.stmt_idx(s), Stmt::Label(_)) {
                overwritten = false;
            } else if !self.is_dead_stmt(StmtId::from_idx(s))
                && matches!(
                    self.body.stmt_idx(s),
                    Stmt::Assign { target, .. }
                        if matches!(
                            self.body.expr_idx(*target),
                            Expr::Path(lhs) if NormName::intern(lhs.as_str()) == target_name
                        )
                )
            {
                overwritten = true;
            }
        }
        false
    }
}
