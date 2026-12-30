use super::*;

/// A zero-argument `Метаданные()` / `Metadata()` call whose receiver is proven to hold a
/// form-data structure (`ДанныеФормыСтруктура`, with or without a collection) on every
/// executable path reaching the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormDataMetadataCall {
    pub call: ExprId,
    pub receiver: ExprId,
    /// `Some(true)` when every reachable path's underlying object kind has a reference
    /// (`.Ссылка`), `Some(false)` when none of them does (e.g. a data processor, report or
    /// information register record manager), and `None` when unknown or mixed across paths.
    pub underlying_has_ref: Option<bool>,
}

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

    /// Collects zero-argument `Метаданные()` / `Metadata()` calls in this body whose receiver
    /// holds a form-data structure on every executable path reaching the call.
    ///
    /// Runs at the end of body inference so loop back-edges and branch guards are all settled.
    /// Bodies without any form-data structure expression skip reaching definitions entirely.
    pub(super) fn finish_form_data_metadata_calls(&mut self) -> Vec<FormDataMetadataCall> {
        if self.owner_is_dead {
            return Vec::new();
        }
        let mut candidates = Vec::new();
        let mut has_form_data = false;
        for (call_id, expr) in self.body.exprs_iter() {
            let (receiver_idx, method) = match expr {
                Expr::MethodCall { receiver, method, args } if args.is_empty() => {
                    (*receiver, method.as_str())
                }
                Expr::Call { callee, args } if args.is_empty() => {
                    let Expr::Field { base, field } = self.body.expr_idx(*callee) else {
                        continue;
                    };
                    (*base, field.as_str())
                }
                _ => continue,
            };
            if !is_metadata_method_name(method) {
                continue;
            }
            let receiver = ExprId::from_idx(receiver_idx);
            let Some(&receiver_ty) = self.expr_types.get(&receiver) else {
                continue;
            };
            if form_data_structure_has_ref(self.db, receiver_ty).is_some() {
                has_form_data = true;
                candidates.push((call_id, receiver, receiver_ty));
            } else if self.read_through_local_or_ternary(receiver) {
                candidates.push((call_id, receiver, receiver_ty));
            }
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        if !has_form_data
            && !self
                .expr_types
                .values()
                .any(|ty| form_data_structure_has_ref(self.db, *ty).is_some())
        {
            return Vec::new();
        }
        let skipped_stmts: FxHashSet<StmtId> =
            if self.dead_stmts.is_empty() && self.uncompiled_stmts.is_empty() {
                FxHashSet::default()
            } else {
                self.dead_stmts.iter().chain(self.uncompiled_stmts.iter()).copied().collect()
            };
        let mut calls = Vec::with_capacity(candidates.len());
        for (call, receiver, receiver_ty) in candidates {
            if self.enclosing_stmt_of(call).is_some_and(|stmt| {
                skipped_stmts.contains(&stmt)
                    || self.body_stmt_scopes.get(&stmt).is_some_and(|scope| scope.dead_mode)
            }) {
                continue;
            }
            if let Some(underlying_has_ref) =
                self.form_data_structure_has_ref_on_every_path(receiver, receiver_ty)
            {
                calls.push(FormDataMetadataCall { call, receiver, underlying_has_ref });
            }
        }
        calls
    }

    fn form_data_structure_has_ref_on_every_path(
        &mut self,
        receiver: ExprId,
        receiver_ty: TypeId,
    ) -> Option<Option<bool>> {
        if let Some(&checked) = self.checked_receivers.get(&receiver) {
            return form_data_structure_has_ref(self.db, checked);
        }
        if self.branch_guard_rules_out_every_reaching_def(receiver)
            || self.receiver_may_hold_open_result(receiver)
        {
            return None;
        }
        if !self.read_through_local_or_ternary(receiver) {
            return form_data_structure_has_ref(self.db, receiver_ty);
        }
        let own_defs = self.executable_reaching_defs()?;
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            reject_shared_vars: true,
            ..PathWalk::default()
        };
        let types = self.types_on_every_path(receiver, &mut walk)?;
        if types.is_empty() {
            return None;
        }
        let mut combined: Option<Option<bool>> = None;
        for ty in types {
            let path_has_ref = form_data_structure_has_ref(self.db, ty)?;
            combined = match combined {
                None => Some(path_has_ref),
                Some(prev) if prev == path_has_ref => Some(prev),
                Some(_) => Some(None),
            };
        }
        combined
    }

    pub(super) fn closed_form_data_field_receiver(
        &self,
        base_id: ExprId,
        base_ty: TypeId,
        obj_resolver: &dyn crate::object_resolver::MetadataResolution,
        field: &hir_def::Name,
    ) -> bool {
        let Some(projected) =
            crate::field_lookup::project_form_data_for_fields_id(self.db, base_ty)
        else {
            return false;
        };
        if crate::field_enum::metadata_fields_open(self.db, obj_resolver, projected) {
            return false;
        }
        if !self.read_through_local_or_ternary(base_id) {
            return true;
        }
        let Some(own_defs) = self.executable_reaching_defs() else {
            return false;
        };
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            reject_shared_vars: true,
            ..PathWalk::default()
        };
        let Some(types) = self.types_on_every_path(base_id, &mut walk) else {
            return false;
        };
        !types.is_empty() && types.iter().all(|ty| self.value_certainly_lacks_field(*ty, field))
    }

    pub(super) fn form_data_method_miss_allowed(
        &self,
        base_id: ExprId,
        receiver_ty: TypeId,
        method_name: &hir_def::Name,
    ) -> bool {
        if form_data_structure_has_ref(self.db, receiver_ty).is_none()
            || self.checked_receivers.contains_key(&base_id)
            || !self.read_through_local_or_ternary(base_id)
        {
            return true;
        }
        let Some(own_defs) = self.executable_reaching_defs() else {
            return false;
        };
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            reject_shared_vars: true,
            ..PathWalk::default()
        };
        let Some(types) = self.types_on_every_path(base_id, &mut walk) else {
            return false;
        };
        !types.is_empty()
            && types.iter().all(|ty| {
                form_data_structure_has_ref(self.db, *ty).is_some()
                    && crate::method_lookup::lookup_method(self.db, *ty, method_name).is_none()
            })
    }

    /// Whether `expr` is a local written in this body, or a member, an index or a method call
    /// whose receiver chain starts at one.
    pub(super) fn read_through_local(&self, expr: ExprId) -> bool {
        self.read_through_local_inner(expr, false)
    }

    /// Like [`Self::read_through_local`], also descending into `Expr::Ternary` arms for
    /// callers whose `PathWalk` expands ternaries with `weigh_possible_writes = true`.
    fn read_through_local_or_ternary(&self, expr: ExprId) -> bool {
        self.read_through_local_inner(expr, true)
    }

    fn read_through_local_inner(&self, expr: ExprId, include_ternary: bool) -> bool {
        match self.body.expr(expr) {
            Expr::Path(name) => self.body_writes_name(name),
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                self.read_through_local_inner(ExprId::from_idx(*base), include_ternary)
            }
            Expr::MethodCall { receiver, .. } => {
                self.read_through_local_inner(ExprId::from_idx(*receiver), include_ternary)
            }
            Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                Expr::Field { base, .. } => {
                    self.read_through_local_inner(ExprId::from_idx(*base), include_ternary)
                }
                _ => false,
            },
            Expr::Ternary { then_expr, else_expr, .. } if include_ternary => {
                self.read_through_local_inner(ExprId::from_idx(*then_expr), include_ternary)
                    || self.read_through_local_inner(ExprId::from_idx(*else_expr), include_ternary)
            }
            _ => false,
        }
    }

    /// False when a write reaching the local `receiver_expr` is read through may hold a value
    /// with `field`.
    ///
    /// The writes are followed through [`Self::types_on_every_path`] with
    /// [`PathWalk::inferred_leaves`], so a write is judged by the type inferred for its own
    /// right-hand side unless that value is itself read through a local, whose writes are then
    /// judged in turn; a member, an index or a method call of a local holds one type only when
    /// the local does. A receiver read through no local written in this body answers true. A
    /// parameter or a declaration reaching the read, a loop element of an unknown collection and
    /// an untyped write may hold anything. A value a call writes through a by-reference argument
    /// or `Выполнить` assigns is not among the writes, as for any other read of the object.
    pub(super) fn metadata_miss_holds_on_every_write(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        if !self.read_through_local(receiver_expr) {
            return true;
        }
        let mut walk = PathWalk { inferred_leaves: true, ..PathWalk::default() };
        let Some(types) = self.types_on_every_path(receiver_expr, &mut walk) else {
            return false;
        };
        !types.is_empty() && types.iter().all(|ty| self.value_certainly_lacks_field(*ty, field))
    }

    /// Whether a value of `ty` cannot answer `field`: an empty value, or a metadata object whose
    /// field set is closed and lacks it. Every alternative of a union must be such a value.
    pub(super) fn value_certainly_lacks_field(&self, ty: TypeId, field: &hir_def::Name) -> bool {
        match self.db.lookup_type(ty) {
            TypeKind::Undefined | TypeKind::Null => true,
            TypeKind::Union(arms) => {
                arms.iter().all(|arm| self.value_certainly_lacks_field(*arm, field))
            }
            TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. } => {
                let obj_resolver =
                    crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
                !crate::field_enum::metadata_fields_open(self.db, &obj_resolver, ty)
                    && self.lacks_field(ty, field)
            }
            TypeKind::FormData { .. } => self.form_data_certainly_lacks_field(ty, field),
            _ => false,
        }
    }

    pub(super) fn form_data_certainly_lacks_field(
        &self,
        ty: TypeId,
        field: &hir_def::Name,
    ) -> bool {
        crate::field_lookup::project_form_data_for_fields_id(self.db, ty).is_some_and(|projected| {
            let obj_resolver =
                crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
            !crate::field_enum::metadata_fields_open(self.db, &obj_resolver, projected)
                && self.lacks_field(ty, field)
        })
    }
}

fn is_metadata_method_name(name: &str) -> bool {
    stdx::case::eq_ignore_case(name, "метаданные") || name.eq_ignore_ascii_case("metadata")
}

fn form_data_structure_has_ref(db: &dyn TypeKernelDb, ty: TypeId) -> Option<Option<bool>> {
    match db.lookup_type(ty) {
        TypeKind::FormData {
            kind: FormDataFacet::Structure | FormDataFacet::StructureWithCollection,
            underlying,
        } => Some(underlying.as_ref().map(|owner| {
            !owner.mdo_type.is_register()
                && hir_def::ty::MetadataKind::ref_kind_for(owner.mdo_type).is_some()
        })),
        _ => None,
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
