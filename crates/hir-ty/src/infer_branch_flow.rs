use super::*;

#[derive(Clone, Copy)]
pub(super) enum BranchWriteKind {
    Typed(TypeId),
    Reset,
}

pub(super) struct BranchWriteEntry {
    pub(super) name: NormName,
    pub(super) prev_ty: Option<TypeId>,
    pub(super) prev_reset: bool,
    pub(super) kind: BranchWriteKind,
}

#[derive(Clone, Copy)]
enum BranchFinalWrite {
    Typed(TypeId),
    /// Only carries `Some(ty)` when this branch itself recorded `ty` before resetting.
    Reset(Option<TypeId>),
}

impl<'db> InferenceContext<'db> {
    pub(super) fn infer_if_stmt(&mut self, if_stmt: &hir_def::IfStmt) {
        self.infer_expr(ExprId::from_idx(if_stmt.condition));

        // Fast path: no sibling branches to isolate from, or inside a loop where an
        // earlier branch can reach a later one on the next iteration via the back-edge.
        // shortcut: inside loops (`loop_depth > 0`) sibling branches may reach each other
        // via the loop back-edge; upgrade when `infer` adopts CFG fixed-point typing.
        if self.loop_depth > 0
            || (if_stmt.elsif_branches.is_empty() && if_stmt.else_branch.is_none())
        {
            self.infer_stmts(&if_stmt.then_branch);
            for (cond, branch) in if_stmt.elsif_branches.iter() {
                self.infer_expr(ExprId::from_idx(*cond));
                self.infer_stmts(branch);
            }
            if let Some(else_branch) = &if_stmt.else_branch {
                self.infer_stmts(else_branch);
            }
            return;
        }

        let mut steps: Vec<Vec<(NormName, BranchFinalWrite)>> =
            Vec::with_capacity(2 + 2 * if_stmt.elsif_branches.len());
        let mut sibling_locals = Vec::new();
        let mut cond_logs: Vec<Vec<BranchWriteEntry>> = Vec::new();

        steps.push(self.run_isolated_branch(&if_stmt.then_branch, &mut sibling_locals));

        for (cond, branch) in if_stmt.elsif_branches.iter() {
            // An `ИначеЕсли` condition executes on the false edge of earlier conditions:
            // keep its writes live for its own body and subsequent `ИначеЕсли`/`Иначе`,
            // then replay them in textual order after `КонецЕсли`.
            let cond_mark = self.branch_write_log.len();
            self.branch_write_depth += 1;
            self.infer_expr(ExprId::from_idx(*cond));
            self.branch_write_depth -= 1;
            let cond_writes = collect_final_writes(&self.branch_write_log[cond_mark..]);
            cond_logs.push(self.branch_write_log.drain(cond_mark..).collect());
            if !cond_writes.is_empty() {
                steps.push(cond_writes);
            }

            steps.push(self.run_isolated_branch(branch, &mut sibling_locals));
        }

        if let Some(else_branch) = &if_stmt.else_branch {
            steps.push(self.run_isolated_branch(else_branch, &mut sibling_locals));
        }

        // Roll back `ИначеЕсли` condition writes in reverse order, then drop temporary
        // sibling-local placeholders so state is back to exact post-`if_stmt.condition`.
        for log in cond_logs.into_iter().rev() {
            self.rollback_entries(log.into_iter().rev());
        }
        for name in sibling_locals {
            if !self.var_types.contains_key(&name) {
                self.reset_vars.remove(&name);
            }
        }

        // Replay all branch and condition writes in textual order, preserving the
        // exact post-`If` state contract while having isolated sibling branches
        // from each other during inference.
        for writes in steps {
            for (name, write) in writes {
                match write {
                    BranchFinalWrite::Typed(ty) => self.record_local_type(name, ty),
                    BranchFinalWrite::Reset(summary_ty) => {
                        if let Some(ty) = summary_ty {
                            self.record_local_type(name, ty);
                        }
                        self.reset_local_type(name);
                    }
                }
            }
        }
    }

    fn run_isolated_branch(
        &mut self,
        stmts: &[StmtIdx],
        sibling_locals: &mut Vec<NormName>,
    ) -> Vec<(NormName, BranchFinalWrite)> {
        let mark = self.branch_write_log.len();
        self.branch_write_depth += 1;
        self.infer_stmts(stmts);
        self.branch_write_depth -= 1;

        let writes = collect_final_writes(&self.branch_write_log[mark..]);
        let drained: Vec<BranchWriteEntry> = self.branch_write_log.drain(mark..).collect();
        self.rollback_entries(drained.into_iter().rev());

        // Preserve `FlowLocal` name identity for implicit locals introduced in this
        // branch so sibling branches still run definite-init checks on them, while
        // keeping their value `Unknown` so the branch's type cannot leak.
        for &(name, _) in &writes {
            if !self.var_types.contains_key(&name) && !self.reset_vars.contains(&name) {
                self.reset_vars.insert(name);
                sibling_locals.push(name);
            }
        }

        writes
    }

    fn rollback_entries(&mut self, entries: impl Iterator<Item = BranchWriteEntry>) {
        for entry in entries {
            match entry.prev_ty {
                Some(ty) => {
                    self.var_types.insert(entry.name, ty);
                }
                None => {
                    self.var_types.remove(&entry.name);
                }
            }
            if entry.prev_reset {
                self.reset_vars.insert(entry.name);
            } else {
                self.reset_vars.remove(&entry.name);
            }
        }
    }

    /// True when the receiver is a reassigned local variable and the definitions
    /// that actually reach this use leave the miss unprovable. Sequential
    /// inference records the textually-last assignment type, so at a join the
    /// receiver type may come from another branch; reaching definitions restore
    /// the flow facts and keep the diagnostic alive when the stale type is the
    /// only one that reaches (e.g. straight-line reassignment).
    pub(super) fn method_resolves_on_alternate_assignment(
        &self,
        receiver_expr: ExprId,
        receiver_ty: TypeId,
        method_name: &hir_def::Name,
    ) -> bool {
        let resolves =
            |ty: TypeId| crate::method_lookup::lookup_method(self.db, ty, method_name).is_some();
        let vouches_alone = |ty: TypeId| ty != receiver_ty && (self.is_unknown(ty) || resolves(ty));
        let is_wildcard = |ty: TypeId| matches!(self.db.lookup_type(ty), TypeKind::Any);

        let multi_assigned = match self.body.expr(receiver_expr) {
            Expr::Path(name) => self
                .implicit_locals
                .get(&name.as_str().fold_lower())
                .is_some_and(|info| info.assignments.len() >= 2),
            _ => false,
        };
        if !multi_assigned {
            if !self.read_through_local(receiver_expr) {
                return false;
            }
            let Some(own_defs) = self.executable_reaching_defs() else {
                return false;
            };
            let mut walk =
                PathWalk { inferred_leaves: true, own_defs: Some(own_defs), ..PathWalk::default() };
            return self
                .types_on_every_path(receiver_expr, &mut walk)
                .is_some_and(|types| types.into_iter().any(vouches_alone));
        }

        let Expr::Path(name) = self.body.expr(receiver_expr) else {
            return false;
        };

        // Without flow facts a non-reaching assignment must not vouch for the
        // call (it would hide a real error after a straight-line
        // reassignment), so no reaching definitions — no suppression.
        let name = name.clone();
        let Some(reaching) = self.reaching_assignment_types(receiver_expr, name.as_str()) else {
            return false;
        };

        // One definition that resolves the method, or that inference could not
        // type at all, is enough: it also puts the types recorded for the other
        // paths in doubt, so nothing here is provable.
        if reaching.iter().any(|def| match def.ty {
            Some(ty) => vouches_alone(ty),
            // A reaching definition inference could not type (e.g. a loop
            // back-edge not seen yet) — "method not found" is unprovable.
            None => true,
        }) {
            return true;
        }

        // A declared wildcard — `Произвольный`, or a bare metadata-kind name that
        // documents a family rather than an object (`lower_bare_name_id` lowers a
        // documented `СправочникСсылка` with no catalog behind it to exactly this)
        // — carries no arms, so it cannot witness that a method is absent either.
        // Unlike `Unknown` it is a type inference did record, and it leaves the
        // other paths' types standing: where a definition reaching this very use
        // carries a type of its own that lacks the method, the miss is provable on
        // that path and stays reported.
        let mut wildcard_reaches = false;
        let every_path_unprovable = reaching.iter().all(|def| match def.ty {
            Some(ty) if is_wildcard(ty) => {
                wildcard_reaches = true;
                true
            }
            Some(ty) => resolves(ty),
            None => true,
        });
        every_path_unprovable && wildcard_reaches
    }

    /// False when `base_id` reads through an assigned local and the definitions that actually
    /// reach this statement contradict the read-only verdict (e.g. a branch ending in `Возврат`
    /// left a stale type in `var_types`).
    ///
    /// Empty values (`Undefined`/`Null`) are skipped like in `lookup_field_in_union_intersection`
    /// so a `Если X <> Неопределено` guard keeps reporting writes to the non-empty arm, and
    /// `DefSite::MayWrite` preserves out-arg writes already typed in `var_types` (such as
    /// `Структура.Свойство("Ключ", Выход)`).
    pub(super) fn readonly_property_holds_on_reaching_paths(
        &mut self,
        base_id: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        use dataflow::reaching_defs::DefSite;

        let Some((root_expr, root_name, is_direct_local)) = self.assigned_local_root(base_id)
        else {
            return true;
        };
        let Some(use_stmt) = self.enclosing_stmt_of(base_id) else {
            return true;
        };
        let Some(own_defs) = self.executable_reaching_defs() else {
            return true;
        };
        let Some(raw_defs) = crate::possible_writes::defs_reaching_read_with_index(
            &self.body,
            &own_defs,
            root_name.as_str(),
            root_expr,
            use_stmt,
            None,
        ) else {
            return true;
        };
        let root_ty = self.expr_types.get(&root_expr).copied();

        let mut saw_non_empty = false;
        let mut saw_possible_write = false;
        for def in raw_defs {
            match def.def_site {
                DefSite::MayWrite(_) => {
                    saw_possible_write = true;
                }
                DefSite::Unknown | DefSite::VarDecl(_) => {}
                DefSite::Parameter(binding)
                | DefSite::ForLoop(binding)
                | DefSite::ForEachLoop(binding) => {
                    let ty = self
                        .binding_types
                        .get(&binding)
                        .copied()
                        .unwrap_or_else(|| self.db.unknown());
                    if self.is_empty_receiver_ty(ty) {
                        continue;
                    }
                    saw_non_empty = true;
                    if !self.reaching_root_keeps_readonly(
                        base_id,
                        field,
                        is_direct_local,
                        root_ty,
                        ty,
                    ) {
                        return false;
                    }
                }
                DefSite::Assignment(stmt_raw) => {
                    let stmt = StmtId::from_raw(stmt_raw);
                    let Stmt::Assign { value, .. } = self.body.stmt(stmt) else {
                        return true;
                    };
                    let Some(ty) = self.expr_types.get(&ExprId::from_idx(*value)).copied() else {
                        // A loop back-edge write later in the body has not been inferred yet.
                        return true;
                    };
                    if self.is_empty_receiver_ty(ty) {
                        continue;
                    }
                    saw_non_empty = true;
                    if !self.reaching_root_keeps_readonly(
                        base_id,
                        field,
                        is_direct_local,
                        root_ty,
                        ty,
                    ) {
                        return false;
                    }
                }
            }
        }
        saw_non_empty || saw_possible_write
    }

    fn assigned_local_root(&self, expr: ExprId) -> Option<(ExprId, hir_def::Name, bool)> {
        let mut cur = expr;
        let mut direct = true;
        loop {
            match self.body.expr(cur) {
                Expr::Path(name) => {
                    return self
                        .assigned_var_names
                        .contains(&NormName::intern(name.as_str()))
                        .then(|| (cur, name.clone(), direct));
                }
                Expr::Field { base, .. } | Expr::Index { base, .. } => {
                    cur = ExprId::from_idx(*base);
                    direct = false;
                }
                Expr::MethodCall { receiver, .. } => {
                    cur = ExprId::from_idx(*receiver);
                    direct = false;
                }
                Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                    Expr::Field { base, .. } => {
                        cur = ExprId::from_idx(*base);
                        direct = false;
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
    }

    fn is_empty_receiver_ty(&self, ty: TypeId) -> bool {
        matches!(self.db.lookup_type(ty), TypeKind::Undefined | TypeKind::Null)
    }

    fn reaching_root_keeps_readonly(
        &mut self,
        base_id: ExprId,
        field: &hir_def::Name,
        is_direct_local: bool,
        root_ty: Option<TypeId>,
        reaching_ty: TypeId,
    ) -> bool {
        if is_direct_local {
            self.field_is_readonly_on(base_id, reaching_ty, field)
        } else {
            root_ty.is_some_and(|walked| reaching_ty == walked)
        }
    }

    fn field_is_readonly_on(&mut self, base_id: ExprId, ty: TypeId, field: &hir_def::Name) -> bool {
        match self.db.lookup_type(ty) {
            TypeKind::Union(arms) => {
                let mut saw_non_empty = false;
                for arm in arms.iter().copied() {
                    if self.is_empty_receiver_ty(arm) {
                        continue;
                    }
                    saw_non_empty = true;
                    if !self.field_is_readonly_on(base_id, arm, field) {
                        return false;
                    }
                }
                saw_non_empty
            }
            _ => {
                if let Some(info) = self.form_member_field(base_id, ty, field) {
                    return info.is_readonly;
                }
                let obj_resolver =
                    crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
                crate::field_lookup::lookup_field(self.db, &obj_resolver, ty, field)
                    .filter(|info| {
                        !matches!(
                            info.origin,
                            crate::field_enum::FieldOrigin::PlatformProperty { .. }
                        ) || !self.is_platform_member_removed(ty, field, true)
                    })
                    .is_some_and(|info| info.is_readonly)
            }
        }
    }
}

fn collect_final_writes(entries: &[BranchWriteEntry]) -> Vec<(NormName, BranchFinalWrite)> {
    let mut final_writes: FxHashMap<NormName, BranchFinalWrite> = FxHashMap::default();
    let mut order: Vec<NormName> = Vec::new();
    for entry in entries {
        if !final_writes.contains_key(&entry.name) {
            order.push(entry.name);
        }
        let next = match entry.kind {
            BranchWriteKind::Typed(ty) => BranchFinalWrite::Typed(ty),
            BranchWriteKind::Reset => {
                let prev_in_branch = match final_writes.get(&entry.name).copied() {
                    Some(BranchFinalWrite::Typed(ty)) | Some(BranchFinalWrite::Reset(Some(ty))) => {
                        Some(ty)
                    }
                    _ => None,
                };
                BranchFinalWrite::Reset(prev_in_branch)
            }
        };
        final_writes.insert(entry.name, next);
    }
    order
        .into_iter()
        .filter_map(|name| final_writes.get(&name).copied().map(|w| (name, w)))
        .collect()
}
