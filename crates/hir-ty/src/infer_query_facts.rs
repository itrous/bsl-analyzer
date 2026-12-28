use super::*;

/// Memoised body-level properties shared across call sites inside [`InferenceContext::query_facts`].
#[derive(Default)]
struct QueryFactsCache {
    has_unresolved_jump: Option<bool>,
    has_exits: Option<bool>,
    possible_register_vars: Option<FxHashSet<NormName>>,
}

impl QueryFactsCache {
    fn has_unresolved_jump(&mut self, ctx: &InferenceContext<'_>) -> bool {
        *self
            .has_unresolved_jump
            .get_or_insert_with(|| hir_def::body::events::has_unresolved_jump(&ctx.body))
    }

    fn has_exits(&mut self, ctx: &InferenceContext<'_>) -> bool {
        *self.has_exits.get_or_insert_with(|| {
            ctx.body.stmts_iter().any(|(_, stmt)| {
                matches!(
                    stmt,
                    Stmt::Return { .. }
                        | Stmt::Break
                        | Stmt::Continue
                        | Stmt::Raise { .. }
                        | Stmt::Goto { .. }
                )
            })
        })
    }

    fn possible_register_vars(&mut self, ctx: &InferenceContext<'_>) -> &FxHashSet<NormName> {
        self.possible_register_vars.get_or_insert_with(|| ctx.build_possible_register_vars())
    }
}

impl<'db> InferenceContext<'db> {
    /// The query executions of the finished body. Judged only now: a local's type at a
    /// call is read off the definitions that reach it, some of which the walk meets later.
    pub(super) fn query_facts(&mut self) -> crate::query_in_loop::BodyQueryFacts {
        let bindings: FxHashMap<ExprId, usize> = self
            .call_arg_bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| (binding.call_expr, index))
            .collect();
        let module = self
            .local_symbols
            .as_ref()
            .map_or(hir_def::ModuleId::new(self.context_file_id), |symbols| symbols.module_id());
        let mut facts = crate::query_in_loop::BodyQueryFacts::default();
        let mut cache = QueryFactsCache::default();
        for idx in 0..self.query_call_sites.len() {
            let (call, in_loop_body) = self.query_call_sites[idx];
            if self.body.is_recovered(call) {
                continue;
            }
            let through_rebinding = self.query_execution_kind(call, &bindings, true, &mut cache);
            if let Some(kind) = through_rebinding
                .or_else(|| self.query_execution_kind(call, &bindings, false, &mut cache))
            {
                facts.executions.push(crate::query_in_loop::QueryExecutionSite {
                    call,
                    kind,
                    in_loop_body,
                    proved_through_rebinding: through_rebinding.is_some(),
                });
            } else if let Some(target) =
                self.called_user_method(call, &bindings, module, &mut cache)
            {
                let unreachable = cache.has_exits(self)
                    && !cache.has_unresolved_jump(self)
                    && self
                        .executable_reaching_defs()
                        .is_some_and(|defs| defs.proves_unreachable(call));
                if !unreachable {
                    facts.local_calls.push(crate::query_in_loop::LocalQueryCall {
                        call,
                        target,
                        in_loop_body,
                    });
                }
            }
        }
        facts
    }

    /// The local user method of `module` a call resolved to, verified against the reaching
    /// receiver types when the callee is a field call on a written local.
    fn called_user_method(
        &mut self,
        call: ExprId,
        bindings: &FxHashMap<ExprId, usize>,
        module: hir_def::ModuleId,
        cache: &mut QueryFactsCache,
    ) -> Option<hir_def::MethodId> {
        let Expr::Call { callee, .. } = self.body.expr(call) else { return None };
        let callee = ExprId::from_idx(*callee);
        let binding = &self.call_arg_bindings[*bindings.get(&callee)?];
        let target =
            crate::query_in_loop::selected_user_method(&binding.candidate.resolution.selection)?;
        if target.module != module {
            return None;
        }
        let base_id = match self.body.expr(callee) {
            Expr::Field { base, .. } => Some(ExprId::from_idx(*base)),
            _ => None,
        };
        if let Some(base_id) = base_id {
            if self.receiver_depends_on_written_local(base_id) {
                if cache.has_unresolved_jump(self) {
                    return None;
                }
                let own_defs = self.executable_reaching_defs()?;
                let walked = self.expr_types.get(&base_id).copied()?;
                self.global_export_map();
                let mut walk = PathWalk {
                    inferred_leaves: true,
                    own_defs: Some(own_defs),
                    weigh_possible_writes: true,
                    reject_shared_vars: true,
                    ..PathWalk::default()
                };
                let reaching = self.types_on_every_path(base_id, &mut walk)?;
                let walked_reaches = reaching.iter().any(|ty| {
                    *ty == walked
                        || !crate::query_in_loop::all_leaf_types(self.db, *ty, &mut |leaf| {
                            leaf != walked
                        })
                });
                if !walked_reaches {
                    return None;
                }
            }
        }
        Some(target)
    }

    /// Whether `expr` starts from a local name written in this body (walking through field, index
    /// and method/field-call receiver chains, matching `types_on_every_path`).
    fn receiver_depends_on_written_local(&self, mut expr: ExprId) -> bool {
        loop {
            if self.checked_receivers.contains_key(&expr) {
                return false;
            }
            match self.body.expr(expr) {
                Expr::Path(name) => return self.body_writes_name(name),
                Expr::Field { base, .. } | Expr::Index { base, .. } => {
                    expr = ExprId::from_idx(*base);
                }
                Expr::MethodCall { receiver, .. } => expr = ExprId::from_idx(*receiver),
                Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                    Expr::Field { base, .. } => expr = ExprId::from_idx(*base),
                    _ => return false,
                },
                _ => return false,
            }
        }
    }

    /// The operation a call proves to execute. Reaching definitions are solved on the first call
    /// that names one, as most bodies have none. They are those of the body at hand, which in
    /// an effective module is not the one the module's memoised definitions number, and
    /// without what only dead code carries: such a value is not one a call can see.
    /// `weigh_possible_writes` decides whether a call or `Выполнить` that may rebind the
    /// receiver first leaves it unproved.
    fn query_execution_kind(
        &mut self,
        call: ExprId,
        bindings: &FxHashMap<ExprId, usize>,
        weigh_possible_writes: bool,
        cache: &mut QueryFactsCache,
    ) -> Option<crate::query_in_loop::QueryExecutionKind> {
        use crate::query_in_loop::{
            all_leaf_types, resolves_to_platform_method, selected_platform_method,
            QueryExecutionKind,
        };

        let (receiver, kind, binding_idx) = match self.body.expr(call) {
            Expr::Call { callee, .. } => {
                let callee = ExprId::from_idx(*callee);
                let Expr::Field { base, field } = self.body.expr(callee) else { return None };
                if self.body.is_recovered(callee) {
                    return None;
                }
                // Bound to the callee, so a nested call in an argument cannot answer for it.
                (
                    ExprId::from_idx(*base),
                    QueryExecutionKind::of_method(field)?,
                    bindings.get(&callee).copied(),
                )
            }
            Expr::MethodCall { receiver, method, .. } => {
                (ExprId::from_idx(*receiver), QueryExecutionKind::of_method(method)?, None)
            }
            _ => return None,
        };
        // Unlike `Query.Execute`, register read names (`Получить`, `Выбрать`, ...) are ordinary
        // methods on collections and query selections too, so a receiver that may have been
        // rebound by a call or `Выполнить` cannot prove a register read even for callers.
        if kind == QueryExecutionKind::RegisterRead && !weigh_possible_writes {
            return None;
        }
        // Collections and query results have `Получить` and `Выбрать` too: skip the reaching-defs
        // solve when the receiver cannot hold a register manager on any path.
        if kind == QueryExecutionKind::RegisterRead {
            let may_be_register = if let Some(checked) = self.checked_receivers.get(&receiver) {
                kind.proved_by(self.db, *checked)
            } else if let Expr::Path(name) = self.body.expr(receiver) {
                if self.body_writes_name(name) {
                    cache.possible_register_vars(self).contains(&NormName::intern(name.as_str()))
                } else {
                    self.expr_types.get(&receiver).is_some_and(|ty| kind.proved_by(self.db, *ty))
                }
            } else {
                self.expr_types.get(&receiver).is_some_and(|ty| kind.proved_by(self.db, *ty))
            };
            if !may_be_register {
                return None;
            }
        }

        // The executable definitions are solved over a body with a syntax error too, but a jump
        // to a label the body lacks leaves the paths themselves unknown.
        if cache.has_unresolved_jump(self) {
            return None;
        }
        let own_defs = self.executable_reaching_defs()?;
        if own_defs.proves_unreachable(call) {
            return None;
        }
        if kind == QueryExecutionKind::RegisterRead {
            self.global_export_map();
        }
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes,
            reject_shared_vars: kind == QueryExecutionKind::RegisterRead,
            ..PathWalk::default()
        };
        let receiver_types = self.types_on_every_path(receiver, &mut walk)?;
        if receiver_types.is_empty()
            || !receiver_types.iter().all(|ty| kind.proved_by(self.db, *ty))
        {
            return None;
        }
        // Only reuse the forward walk's binding when it was resolved on the exact single
        // non-union type proved to reach this call; otherwise check every reaching leaf type
        // (including manager-module user overrides and unread bodies for register reads).
        let binding_matches_receiver = binding_idx.is_some()
            && !self.checked_receivers.contains_key(&receiver)
            && receiver_types.len() == 1
            && self.expr_types.get(&receiver) == Some(&receiver_types[0])
            && !matches!(self.db.lookup_type(receiver_types[0]), TypeKind::Union(_));
        if binding_matches_receiver {
            let binding = &self.call_arg_bindings[binding_idx.unwrap()];
            if self.calls_with_unread_target.contains(&binding.call_expr)
                || !selected_platform_method(&binding.candidate.resolution.selection)
            {
                return None;
            }
        } else {
            let (method, args) = match self.body.expr(call) {
                Expr::Call { callee, args } => {
                    let Expr::Field { field, .. } = self.body.expr_idx(*callee) else {
                        return None;
                    };
                    (field, args)
                }
                Expr::MethodCall { method, args, .. } => (method, args),
                _ => return None,
            };
            let argument_types = args
                .iter()
                .map(|arg| {
                    self.expr_types
                        .get(&ExprId::from_idx(*arg))
                        .copied()
                        .unwrap_or_else(|| self.db.unknown())
                })
                .collect::<Vec<_>>();
            let resolver = (kind == QueryExecutionKind::RegisterRead).then(|| self.get_resolver());
            let mut resolves_leaf = |leaf: TypeId| {
                if let Some(resolver) = resolver.as_ref() {
                    if !matches!(
                        crate::method_resolution::resolve_user_call(
                            self.db, leaf, method, resolver
                        ),
                        crate::method_resolution::UserCallTarget::NotUserMethod
                    ) {
                        return false;
                    }
                }
                resolves_to_platform_method(self.db, leaf, method, &argument_types)
            };
            if !receiver_types.iter().all(|ty| all_leaf_types(self.db, *ty, &mut resolves_leaf)) {
                return None;
            }
        }
        Some(kind)
    }

    /// Local names that can hold a register manager on some path: directly seeded by a
    /// register-manager type and propagated across `dst = src` / `Для Каждого dst Из src` copies.
    fn build_possible_register_vars(&self) -> FxHashSet<NormName> {
        use std::collections::VecDeque;

        use crate::query_in_loop::may_yield_register_manager;

        let mut possible = FxHashSet::default();
        let mut copy_edges: FxHashMap<NormName, Vec<NormName>> = FxHashMap::default();
        for (id, binding) in self.body.bindings_iter() {
            if self
                .binding_types
                .get(&id)
                .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
            {
                possible.insert(NormName::intern(binding.name.as_str()));
            }
        }
        for (_, stmt) in self.body.stmts_iter() {
            match stmt {
                Stmt::Assign { target, value } => {
                    if let Expr::Path(written) = self.body.expr_idx(*target) {
                        let dst = NormName::intern(written.as_str());
                        let value_id = ExprId::from_idx(*value);
                        if self
                            .expr_types
                            .get(&value_id)
                            .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
                        {
                            possible.insert(dst);
                        } else if let Expr::Path(src) = self.body.expr(value_id) {
                            copy_edges.entry(NormName::intern(src.as_str())).or_default().push(dst);
                        }
                    }
                }
                Stmt::ForEach { var, collection, .. } => {
                    let dst = NormName::intern(self.body.binding_idx(*var).name.as_str());
                    let coll_id = ExprId::from_idx(*collection);
                    if self
                        .expr_types
                        .get(&coll_id)
                        .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
                    {
                        possible.insert(dst);
                    } else if let Expr::Path(src) = self.body.expr(coll_id) {
                        copy_edges.entry(NormName::intern(src.as_str())).or_default().push(dst);
                    }
                }
                _ => {}
            }
        }
        for (&expr, &ty) in &self.checked_receivers {
            if let Expr::Path(name) = self.body.expr(expr) {
                if may_yield_register_manager(self.db, ty) {
                    possible.insert(NormName::intern(name.as_str()));
                }
            }
        }
        if possible.is_empty() {
            return possible;
        }
        let mut queue: VecDeque<NormName> = possible.iter().copied().collect();
        while let Some(src) = queue.pop_front() {
            if let Some(dsts) = copy_edges.get(&src) {
                for &dst in dsts {
                    if possible.insert(dst) {
                        queue.push_back(dst);
                    }
                }
            }
        }
        possible
    }
}
