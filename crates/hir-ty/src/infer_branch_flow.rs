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

    /// True when the receiver is a reassigned local variable or loop-bound local and the
    /// definitions that actually reach this use leave the miss unprovable. Sequential
    /// inference records the textually-last assignment type, so at a join the
    /// receiver type may come from another branch; reaching definitions restore
    /// the flow facts and keep the diagnostic alive when the stale type is the
    /// only one that reaches (e.g. straight-line reassignment).
    pub(super) fn method_resolves_on_alternate_assignment(
        &mut self,
        receiver_expr: ExprId,
        receiver_ty: TypeId,
        method_name: &hir_def::Name,
    ) -> bool {
        let db = self.db;
        let resolves =
            |ty: TypeId| crate::method_lookup::lookup_method(db, ty, method_name).is_some();
        let vouches_alone = |ty: TypeId| {
            ty != receiver_ty && (matches!(db.lookup_type(ty), TypeKind::Unknown) || resolves(ty))
        };
        let is_wildcard = |ty: TypeId| matches!(db.lookup_type(ty), TypeKind::Any);

        let tracked_by_reaching = match self.body.expr(receiver_expr) {
            Expr::Path(name) => {
                self.implicit_locals
                    .get(&name.as_str().fold_lower())
                    .is_some_and(|info| info.assignments.len() >= 2)
                    || self.body_loop_vars_map().contains_key(&NormName::intern(name.as_str()))
            }
            _ => false,
        };
        if !tracked_by_reaching {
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

        // For a `Для Каждого` binding, `binding_types` records only the element type of the
        // collection's textually-last type; follow the collection across every path so a
        // branch-selected collection keeps all of its element types visible. An untyped
        // container (e.g. `Новый Массив`) yields `Any` as its platform element type, which
        // means the runtime element type is unknown on that path (`None`).
        let mut effective_types: Vec<Option<TypeId>> = Vec::with_capacity(reaching.len());
        for def in &reaching {
            if let Some(elem_types) =
                def.binding.and_then(|binding| self.for_each_reaching_element_types(binding))
            {
                effective_types.extend(elem_types);
            } else {
                effective_types.push(def.ty);
            }
        }

        // One definition that resolves the method, or that inference could not
        // type at all, is enough: it also puts the types recorded for the other
        // paths in doubt, so nothing here is provable.
        if effective_types.iter().any(|ty| match *ty {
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
        let every_path_unprovable = effective_types.iter().all(|ty| match *ty {
            Some(ty) if is_wildcard(ty) => {
                wildcard_reaches = true;
                true
            }
            Some(ty) => resolves(ty),
            None => true,
        });
        every_path_unprovable && wildcard_reaches
    }

    fn for_each_reaching_element_types(
        &mut self,
        binding: BindingId,
    ) -> Option<Vec<Option<TypeId>>> {
        let loop_stmt = self.loop_stmt_of_binding(binding)?;
        let hir_def::hir::Stmt::ForEach { collection, .. } = self.body.stmt(loop_stmt) else {
            return None;
        };
        let collection_expr = ExprId::from_idx(*collection);
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: self.executable_reaching_defs(),
            ..PathWalk::default()
        };
        if let Some(coll_types) = self.types_on_every_path(collection_expr, &mut walk) {
            if !coll_types.is_empty() {
                return Some(
                    coll_types
                        .into_iter()
                        .map(|coll_ty| self.for_each_element_ty(collection_expr, coll_ty))
                        .collect(),
                );
            }
        }
        let Expr::Path(coll_name) = self.body.expr(collection_expr) else {
            return None;
        };
        let coll_name = coll_name.clone();
        let raw =
            self.executable_reaching_defs().or_else(|| self.reaching_defs()).and_then(|defs| {
                use hir_def::body::events::EvalPoint;
                match defs.events().point_of(collection_expr)? {
                    EvalPoint::Header(header) => {
                        defs.defs_for_var_at_header(coll_name.as_str(), header)
                    }
                    EvalPoint::Stmt(stmt) => defs.defs_for_var_at_stmt(coll_name.as_str(), stmt),
                }
            })?;
        let coll_defs = self.reaching_defs_of(raw);
        if coll_defs.is_empty() {
            return None;
        }
        Some(
            coll_defs
                .into_iter()
                .map(|coll_def| {
                    coll_def
                        .ty
                        .and_then(|coll_ty| self.for_each_element_ty(collection_expr, coll_ty))
                })
                .collect(),
        )
    }

    fn for_each_element_ty(&mut self, collection_expr: ExprId, coll_ty: TypeId) -> Option<TypeId> {
        self.register_records_element_ty(collection_expr, coll_ty)
            .or_else(|| crate::iteration_lookup::resolve_iter_element_ty(self.db, coll_ty))
            .filter(|ty| !matches!(self.db.lookup_type(*ty), TypeKind::Any))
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
