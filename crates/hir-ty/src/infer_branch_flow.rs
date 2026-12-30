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

    /// False when `base_id` reads through an assigned local and some reaching path carries a
    /// value on which `field` is not read-only (e.g. a branch with `Возврат` left a stale type
    /// in `var_types`).
    pub(super) fn readonly_property_holds_on_reaching_paths(
        &mut self,
        base_id: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        if !self.read_through_assigned_local(base_id) {
            return true;
        }
        let Some(own_defs) = self.executable_reaching_defs() else {
            return true;
        };
        let mut walk =
            PathWalk { inferred_leaves: true, own_defs: Some(own_defs), ..PathWalk::default() };
        let Some(reaching) = self.types_on_every_path(base_id, &mut walk) else {
            return true;
        };
        !reaching.is_empty()
            && reaching.into_iter().all(|ty| self.field_is_readonly_on(base_id, ty, field))
    }

    fn read_through_assigned_local(&self, mut expr: ExprId) -> bool {
        loop {
            match self.body.expr(expr) {
                Expr::Path(name) => {
                    return self.assigned_var_names.contains(&NormName::intern(name.as_str()));
                }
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

    fn field_is_readonly_on(&mut self, base_id: ExprId, ty: TypeId, field: &hir_def::Name) -> bool {
        match self.db.lookup_type(ty) {
            TypeKind::Union(arms) => {
                !arms.is_empty()
                    && arms.iter().all(|arm| self.field_is_readonly_on(base_id, *arm, field))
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
