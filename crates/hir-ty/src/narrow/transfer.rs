//! Dataflow transfer function for type narrowing.

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use cfg::CfgEdgeType;
use dataflow::Transfer;
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::hir::{Expr, Stmt};
use hir_def::{ExprId, IdConversion, Name};
use la_arena::{Idx, RawIdx};
use rustc_hash::{FxHashMap, FxHashSet};

use super::call_rebound::CallRebound;
use super::{
    arm_set_from_type_id, checked_type_by_name, confirmed_arms, fold_name,
    guard_confirms_undefined, guard_excludes_undefined, guard_var, insert_if_informative,
    is_same_runtime_type, is_unknown_arms, merge_snapshots, recognize_guard_callees, ty_difference,
    ty_difference_unfilled_witnesses, unknown_arms, ExprIdx, Guard, NarrowState, NarrowValue,
    StmtIdx, VarSnapshot,
};

/// Who answered a request for the arms a variable carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArmSource {
    /// The dataflow state: a narrowed or unknown type at this point, authoritative.
    Flow,
    /// An opaque write at this point whose RHS type is known from inference.
    Opaque,
    /// The flow-insensitive first read of the name; it may describe another value.
    Bootstrap,
}

type PreprocKey = cfg::PreprocDecisionKey;

#[derive(Clone)]
pub(crate) struct NarrowingTransfer<'db> {
    pub(super) db: &'db dyn TypeKernelDb,
    pub(super) base_types: FxHashMap<Name, TypeId>,
    /// Expression types from inference for RHS of opaque assignments (`Новый`, calls, etc.).
    expr_types: Option<&'db FxHashMap<ExprId, TypeId>>,
    /// Callee `ExprId`s of unshadowed platform `Макс`/`Мин` calls in this body.
    builtin_first_arg_callees: FxHashSet<ExprId>,
    /// Assignment targets the platform refuses to rebind (unwritable global-context properties
    /// and read-only form-self properties).
    rejected_targets: FxHashSet<ExprIdx>,
    /// Assignment targets resolved to writable form-self properties: writing them invalidates
    /// prior narrowing without substituting the property's type with the RHS.
    form_member_targets: FxHashSet<ExprIdx>,
    /// The names, folded, that a call or `Выполнить` in a statement may write back. A call that
    /// may write the name back changes its value as surely as an assignment does, so the state
    /// must forget it there. Empty when the caller cannot answer, which is the blind behaviour.
    call_rebound: FxHashMap<StmtIdx, Box<[Name]>>,
    /// The same, for the header expressions (`Если`, `Пока`, `Для` conditions and bounds), which
    /// the dataflow evaluates through `transfer_expr` and not through a statement.
    header_rebound: FxHashMap<ExprIdx, Box<[Name]>>,
    /// The guard callees, folded, that a declaration of the module or of the global context takes
    /// over: a call to one is that function, not the platform's, and proves nothing. Empty when
    /// the caller cannot answer, which is the blind behaviour.
    pub(super) shadowed_guard_callees: FxHashSet<Name>,
    /// Statements in preprocessor branches no environment compiles: their writes never run.
    pub(super) dead_stmts: FxHashSet<StmtIdx>,
    /// Header expressions belonging to statements in `dead_stmts`.
    dead_headers: FxHashSet<ExprIdx>,
    /// Loop variable bindings belonging to loops in `dead_stmts`.
    dead_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Loop variable bindings belonging to `Для Каждого` loops (their `FalseBranch` exit does
    /// not overwrite the loop variable).
    for_each_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Statements/headers/loop-vars whose CFG vertex actually has an outgoing `Exception` edge:
    /// outside protected `Попытка` regions `state.exceptional` is never built.
    exception_stmts: FxHashSet<StmtIdx>,
    exception_headers: FxHashSet<ExprIdx>,
    exception_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Current-module `Перем` declarations referenced in the body.
    pub(super) own_module_vars: FxHashSet<intern::NormName>,
    /// By-reference parameters (`!is_val`) of the body, folded. Two by-ref parameters (or a
    /// by-ref parameter and a module variable) may alias the same storage cell at the caller.
    pub(super) by_ref_params: FxHashSet<Name>,
    /// Module-level and application-module exported `Перем` variables invalidated by any
    /// mutating call or `Выполнить` (filtered per compilation-environment class).
    pub(super) call_mutable_module_vars: Vec<Name>,
    /// Statements containing a non-constructor, non-guard call or `Выполнить` that invalidates
    /// narrowed module variables.
    module_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a non-constructor, non-guard call that invalidates narrowed
    /// module variables.
    module_mutating_headers: FxHashSet<ExprIdx>,
    /// Statements containing `Выполнить` or a call that may mutate module/caller state (excludes
    /// constructors, unshadowed guard built-ins, and pure state-free platform globals).
    not_undefined_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a call that may mutate module/caller state.
    not_undefined_mutating_headers: FxHashSet<ExprIdx>,
    /// Per-`PreprocCondition` branch truth values for the active environment equivalence class.
    preproc_decisions: FxHashMap<PreprocKey, Option<bool>>,
    /// Whether to fall back to syntactic `*.Свойство(k, out)` invalidation (used only by
    /// standalone `narrow_body` when `call_rebound` from inference is unavailable).
    pub(super) syntactic_property_outputs: bool,
}

impl<'db> NarrowingTransfer<'db> {
    pub(crate) fn new(db: &'db dyn TypeKernelDb, base_types: FxHashMap<Name, TypeId>) -> Self {
        Self {
            db,
            base_types,
            expr_types: None,
            builtin_first_arg_callees: FxHashSet::default(),
            rejected_targets: FxHashSet::default(),
            form_member_targets: FxHashSet::default(),
            call_rebound: FxHashMap::default(),
            header_rebound: FxHashMap::default(),
            shadowed_guard_callees: FxHashSet::default(),
            dead_stmts: FxHashSet::default(),
            dead_headers: FxHashSet::default(),
            dead_loop_vars: FxHashSet::default(),
            for_each_loop_vars: FxHashSet::default(),
            exception_stmts: FxHashSet::default(),
            exception_headers: FxHashSet::default(),
            exception_loop_vars: FxHashSet::default(),
            own_module_vars: FxHashSet::default(),
            by_ref_params: FxHashSet::default(),
            call_mutable_module_vars: Vec::new(),
            module_mutating_stmts: FxHashSet::default(),
            module_mutating_headers: FxHashSet::default(),
            not_undefined_mutating_stmts: FxHashSet::default(),
            not_undefined_mutating_headers: FxHashSet::default(),
            preproc_decisions: FxHashMap::default(),
            syntactic_property_outputs: true,
        }
    }

    pub(super) fn with_cfg_metadata(mut self, cfg: &cfg::ControlFlowGraph, body: &Body) -> Self {
        for param_id in body.params() {
            let binding = body.binding(param_id);
            if !binding.is_val {
                self.by_ref_params.insert(fold_name(&binding.name));
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::ForEach { var, .. } = stmt {
                self.for_each_loop_vars.insert(hir_def::BindingId::from_idx(*var));
            }
        }
        for (node, vertex) in cfg.vertices() {
            let has_exception =
                cfg.outgoing_edges(node).any(|(_, edge)| *edge == CfgEdgeType::Exception);
            if !has_exception {
                continue;
            }
            match vertex {
                cfg::CfgVertex::BasicBlock(bb) => {
                    for &stmt_id in bb.statements() {
                        self.exception_stmts.insert(stmt_id.to_idx());
                    }
                }
                cfg::CfgVertex::Conditional(v) => {
                    self.exception_headers.insert(v.condition.to_idx());
                }
                cfg::CfgVertex::WhileHeader(v) => {
                    self.exception_headers.insert(v.condition.to_idx());
                }
                cfg::CfgVertex::LoopEntry(v) => {
                    for &root in v.roots() {
                        self.exception_headers.insert(root.to_idx());
                    }
                }
                cfg::CfgVertex::ForHeader(v) => {
                    self.exception_loop_vars.insert(v.loop_var);
                }
                cfg::CfgVertex::ForEachHeader(v) => {
                    self.exception_loop_vars.insert(v.loop_var);
                }
                _ => {}
            }
        }
        self
    }

    pub(super) fn with_expr_types(mut self, expr_types: &'db FxHashMap<ExprId, TypeId>) -> Self {
        self.expr_types = Some(expr_types);
        self
    }

    pub(super) fn with_builtin_first_arg_callees(mut self, callees: FxHashSet<ExprId>) -> Self {
        self.builtin_first_arg_callees = callees;
        self
    }

    pub(super) fn with_shadowed_guard_callees(mut self, shadowed: FxHashSet<Name>) -> Self {
        self.shadowed_guard_callees = shadowed;
        self
    }

    pub(super) fn with_shared_module_vars(
        mut self,
        shared: crate::infer::SharedModuleVars,
    ) -> Self {
        self.own_module_vars = shared.own_by_norm;
        self.call_mutable_module_vars = shared.call_mutable.into_iter().collect();
        self
    }

    pub(super) fn with_preproc_decisions(
        mut self,
        decisions: FxHashMap<PreprocKey, Option<bool>>,
        class_locals: &FxHashSet<intern::NormName>,
    ) -> Self {
        if !class_locals.is_empty() {
            self.own_module_vars.retain(|norm| !class_locals.contains(norm));
            self.call_mutable_module_vars
                .retain(|name| !class_locals.contains(&intern::NormName::intern(name.as_str())));
        }
        self.preproc_decisions = decisions;
        self
    }

    pub(super) fn with_call_rebound(mut self, call_rebound: CallRebound) -> Self {
        self.call_rebound = call_rebound.stmts;
        self.header_rebound = call_rebound.headers;
        self.module_mutating_stmts = call_rebound.module_mutating_stmts;
        self.module_mutating_headers = call_rebound.module_mutating_headers;
        self.not_undefined_mutating_stmts = call_rebound.not_undefined_mutating_stmts;
        self.not_undefined_mutating_headers = call_rebound.not_undefined_mutating_headers;
        self.syntactic_property_outputs = false;
        self
    }

    pub(super) fn with_dead_stmts(mut self, dead_stmts: FxHashSet<StmtIdx>, body: &Body) -> Self {
        let mut dead_headers = FxHashSet::default();
        let mut dead_loop_vars = FxHashSet::default();
        for &stmt_idx in &dead_stmts {
            match body.stmt_idx(stmt_idx) {
                Stmt::If(if_stmt) => {
                    dead_headers.insert(if_stmt.condition);
                    for (cond, _) in if_stmt.elsif_branches.iter() {
                        dead_headers.insert(*cond);
                    }
                }
                Stmt::While { condition, .. } => {
                    dead_headers.insert(*condition);
                }
                Stmt::For { var, from, to, .. } => {
                    dead_headers.insert(*from);
                    dead_headers.insert(*to);
                    dead_loop_vars.insert(hir_def::BindingId::from_idx(*var));
                }
                Stmt::ForEach { var, collection, .. } => {
                    dead_headers.insert(*collection);
                    dead_loop_vars.insert(hir_def::BindingId::from_idx(*var));
                }
                _ => {}
            }
        }
        self.dead_stmts = dead_stmts;
        self.dead_headers = dead_headers;
        self.dead_loop_vars = dead_loop_vars;
        self
    }

    pub(super) fn with_rejected_targets(mut self, rejected_targets: FxHashSet<ExprIdx>) -> Self {
        self.rejected_targets = rejected_targets;
        self
    }

    pub(super) fn with_form_member_targets(
        mut self,
        form_member_targets: FxHashSet<ExprIdx>,
    ) -> Self {
        self.form_member_targets = form_member_targets;
        self
    }

    fn kill_not_undefined_and_aliases(
        &self,
        state: &mut NarrowState,
        folded: &Name,
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        if state.not_undefined.remove(folded) {
            on_kill_not_undefined(folded);
        }
        if state.not_undefined.is_empty() {
            return;
        }
        let is_by_ref = self.by_ref_params.contains(folded);
        let is_own_module =
            self.own_module_vars.contains(&intern::NormName::intern(folded.as_str()));
        if !is_by_ref && !is_own_module {
            return;
        }
        for alias in &self.by_ref_params {
            if state.not_undefined.remove(alias) {
                on_kill_not_undefined(alias);
            }
        }
        if is_by_ref {
            for &var_norm in &self.own_module_vars {
                let mod_name = Name::new(var_norm.as_str());
                if state.not_undefined.remove(&mod_name) {
                    on_kill_not_undefined(&mod_name);
                }
            }
        }
    }

    fn forget_folded(&self, state: &mut NarrowState, folded: Name) {
        self.kill_not_undefined_and_aliases(state, &folded, &mut |_| {});
        state.narrowed.insert(folded, NarrowValue::Opaque(Box::new([])));
    }

    pub(super) fn forget_name(&self, state: &mut NarrowState, name: &Name) {
        self.forget_folded(state, fold_name(name));
    }

    fn forget_property_outputs(&self, body: &Body, expr: ExprIdx, state: &mut NarrowState) {
        for_each_expr_child(body, expr, &mut |child| {
            self.forget_property_outputs(body, child, state);
        });
        if let Some((_, output, _)) = crate::structure_keys::property_out_arg(body, expr) {
            self.forget_name(state, output);
        }
    }

    pub(super) fn apply_guard(&self, state: &mut NarrowState, guard: &Guard, on_true: bool) {
        if guard_excludes_undefined(self.db, guard, on_true) {
            state.not_undefined.insert(fold_name(guard_var(guard)));
        } else if guard_confirms_undefined(self.db, guard, on_true) {
            state.not_undefined.remove(&fold_name(guard_var(guard)));
        }
        match guard {
            Guard::TypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, on_true);
            }
            Guard::NotTypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, !on_true);
            }
            Guard::IsUndefined { var } => {
                if on_true {
                    insert_if_informative(
                        state,
                        var,
                        arm_set_from_type_id(self.db, self.db.undefined()),
                    );
                } else if let Some(val) = self.complement_of(state, var, self.db.undefined()) {
                    state.narrowed.insert(fold_name(var), val);
                }
            }
            Guard::IsNotUndefined { var } => {
                if on_true {
                    if let Some(val) = self.complement_of(state, var, self.db.undefined()) {
                        state.narrowed.insert(fold_name(var), val);
                    }
                } else {
                    insert_if_informative(
                        state,
                        var,
                        arm_set_from_type_id(self.db, self.db.undefined()),
                    );
                }
            }
            Guard::ValueFilled { var } => {
                if on_true {
                    let Some((current, _)) = self.current_arms(state, var) else {
                        return;
                    };
                    if is_unknown_arms(&current) {
                        return;
                    }
                    let residual = ty_difference_unfilled_witnesses(self.db, &current);
                    if *residual != *current {
                        insert_if_informative(state, var, residual);
                    }
                }
            }
        }
    }

    /// `holds`: the branch is the one where `ТипЗнч(var)` IS the named type.
    fn apply_type_check(&self, state: &mut NarrowState, var: &Name, type_name: &str, holds: bool) {
        let Some(matched) = checked_type_by_name(self.db, type_name) else {
            // A name nothing resolves is a gap, and a gap must never surface as the stale type
            // the variable carried before the check. Where the value IS that type it is of no
            // known type; where it is NOT, the excluded type is unknown too, so nothing can be
            // subtracted and the type before the check is what is left.
            if holds {
                state.narrowed.insert(fold_name(var), NarrowValue::Unknown);
            }
            return;
        };
        if holds {
            let confirmed = self
                .current_arms(state, var)
                .map(|(current, _)| confirmed_arms(self.db, &current, matched))
                .unwrap_or_default();
            let arms = if confirmed.is_empty() {
                arm_set_from_type_id(self.db, matched)
            } else {
                confirmed
            };
            insert_if_informative(state, var, arms);
        } else if let Some(val) = self.complement_of(state, var, matched) {
            state.narrowed.insert(fold_name(var), val);
        }
    }

    /// The type `var` carries at this point, with the source that answered: the flow-sensitive
    /// arm set when the state holds one, an opaque write's own RHS arms when known, and the
    /// first-read base only when the variable has not been overwritten on this path.
    fn current_arms(&self, state: &NarrowState, var: &Name) -> Option<(Box<[TypeId]>, ArmSource)> {
        let folded = fold_name(var);
        match state.narrowed.get(&folded) {
            Some(NarrowValue::Narrowed(arms)) => Some((arms.clone(), ArmSource::Flow)),
            Some(NarrowValue::Unknown) => Some((unknown_arms(), ArmSource::Flow)),
            Some(NarrowValue::Base(arms)) => Some((arms.clone(), ArmSource::Bootstrap)),
            Some(NarrowValue::Opaque(arms)) => {
                (!arms.is_empty()).then(|| (arms.clone(), ArmSource::Opaque))
            }
            None => {
                let &base = self.base_types.get(&folded)?;
                Some((arm_set_from_type_id(self.db, base), ArmSource::Bootstrap))
            }
        }
    }

    /// What is left of `var` once `matched` is excluded.
    ///
    /// A flow-sensitive narrowed set that does not carry `matched` stays as it is. A bootstrap
    /// or opaque set that does not carry it proves nothing new, so the answer is `None`.
    fn complement_of(
        &self,
        state: &NarrowState,
        var: &Name,
        matched: TypeId,
    ) -> Option<NarrowValue> {
        let (arms, source) = self.current_arms(state, var)?;
        if is_unknown_arms(&arms) {
            return Some(NarrowValue::Unknown);
        }
        let carries_matched = arms.iter().any(|arm| is_same_runtime_type(self.db, *arm, matched));
        if source != ArmSource::Flow && !carries_matched {
            return None;
        }
        let remaining = ty_difference(self.db, &arms, matched);
        (!remaining.is_empty()).then_some(NarrowValue::Narrowed(remaining))
    }

    fn infer_rhs_value(&self, value: ExprIdx, state: &NarrowState, body: &Body) -> NarrowValue {
        crate::infer::eval_narrow_rhs(
            self.db,
            body,
            value,
            self.expr_types,
            &self.builtin_first_arg_callees,
            &|name| {
                let folded = fold_name(name);
                let val = if let Some(val) = state.narrowed.get(&folded) {
                    match val {
                        NarrowValue::Base(arms) => NarrowValue::Narrowed(arms.clone()),
                        other => other.clone(),
                    }
                } else if let Some(&base) = self.base_types.get(&folded) {
                    let arms = arm_set_from_type_id(self.db, base);
                    if arms.is_empty() {
                        NarrowValue::Opaque(Box::new([]))
                    } else {
                        NarrowValue::Narrowed(arms)
                    }
                } else {
                    NarrowValue::Opaque(Box::new([]))
                };
                if body.is_await_expression(value) {
                    self.unwrap_awaited_narrow_value(val)
                } else {
                    val
                }
            },
            &|g, on_true, prev| {
                let folded = fold_name(guard_var(g));
                let mut one = NarrowState::default();
                if let Some(v) = prev.or_else(|| state.narrowed.get(&folded)) {
                    one.narrowed.insert(folded.clone(), v.clone());
                }
                self.apply_guard(&mut one, g, on_true);
                one.narrowed.remove(&folded)
            },
            &|cs| cs.iter().any(|c| self.shadowed_guard_callees.contains(&fold_name(c))),
        )
    }
    fn unwrap_awaited_narrow_value(&self, val: NarrowValue) -> NarrowValue {
        let has_promise = |arms: &[TypeId]| {
            arms.iter()
                .any(|&arm| crate::platform_type_name::unwrap_awaited_promise(self.db, arm) != arm)
        };
        match val {
            NarrowValue::Narrowed(arms) if has_promise(&arms) => {
                NarrowValue::Narrowed(unknown_arms())
            }
            NarrowValue::Opaque(arms) if has_promise(&arms) => NarrowValue::Opaque(unknown_arms()),
            other => other,
        }
    }

    fn set_and_notify(
        &self,
        state: &mut NarrowState,
        folded: Name,
        val: NarrowValue,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        self.kill_not_undefined_and_aliases(state, &folded, on_kill_not_undefined);
        if state.narrowed.get(&folded) != Some(&val) {
            on_change(&folded, &val);
            state.narrowed.insert(folded, val);
        }
    }

    fn forget_property_outputs_notify(
        &self,
        body: &Body,
        expr: ExprIdx,
        state: &mut NarrowState,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        for_each_expr_child(body, expr, &mut |child| {
            self.forget_property_outputs_notify(
                body,
                child,
                state,
                on_change,
                on_kill_not_undefined,
            );
        });
        if let Some((_, output, _)) = crate::structure_keys::property_out_arg(body, expr) {
            self.set_and_notify(
                state,
                fold_name(output),
                NarrowValue::Opaque(Box::new([])),
                on_change,
                on_kill_not_undefined,
            );
        }
    }

    /// Applies one statement to `state` in place, reporting each variable whose entry changed.
    pub(super) fn apply_stmt_in_place(
        &self,
        stmt_idx: StmtIdx,
        state: &mut NarrowState,
        body: &Body,
        track_exceptional: bool,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        if self.dead_stmts.contains(&stmt_idx) {
            *state = NarrowState::unreachable_bottom();
            return;
        }
        if self.syntactic_property_outputs {
            for_each_stmt_expr_root(body, stmt_idx, &mut |expr| {
                self.forget_property_outputs_notify(
                    body,
                    expr,
                    state,
                    on_change,
                    on_kill_not_undefined,
                );
            });
        }
        if let Some(names) = self.call_rebound.get(&stmt_idx) {
            for name in names.iter() {
                self.set_and_notify(
                    state,
                    name.clone(),
                    NarrowValue::Opaque(Box::new([])),
                    on_change,
                    on_kill_not_undefined,
                );
            }
        }
        if matches!(body.stmt_idx(stmt_idx), Stmt::Execute { .. }) {
            for folded in state.not_undefined.drain() {
                on_kill_not_undefined(&folded);
            }
        }
        if !self.call_mutable_module_vars.is_empty()
            && self.module_mutating_stmts.contains(&stmt_idx)
        {
            let opaque = NarrowValue::Opaque(Box::new([]));
            for name in &self.call_mutable_module_vars {
                if state.narrowed.get(name) != Some(&opaque) {
                    on_change(name, &opaque);
                    state.narrowed.insert(name.clone(), opaque.clone());
                }
            }
        }
        if (!self.call_mutable_module_vars.is_empty() || !self.by_ref_params.is_empty())
            && self.not_undefined_mutating_stmts.contains(&stmt_idx)
        {
            for name in &self.call_mutable_module_vars {
                if state.not_undefined.remove(name) {
                    on_kill_not_undefined(name);
                }
            }
            for param in &self.by_ref_params {
                if state.not_undefined.remove(param) {
                    on_kill_not_undefined(param);
                }
            }
        }
        if track_exceptional
            && self.exception_stmts.contains(&stmt_idx)
            && !dataflow::is_non_raising_assignment(body, stmt_idx)
        {
            state.exceptional = Some(match &state.exceptional {
                Some(prev) => merge_snapshots(prev, &state.narrowed, &state.not_undefined),
                None => VarSnapshot {
                    narrowed: state.narrowed.clone(),
                    not_undefined: state.not_undefined.clone(),
                },
            });
        }
        if let Stmt::Assign { target, value } = body.stmt_idx(stmt_idx) {
            match body.expr_idx(*target) {
                Expr::Path(name) => {
                    if self.rejected_targets.contains(target) {
                        return;
                    }
                    if self.form_member_targets.contains(target) {
                        self.set_and_notify(
                            state,
                            fold_name(name),
                            NarrowValue::Opaque(Box::new([])),
                            on_change,
                            on_kill_not_undefined,
                        );
                        return;
                    }
                    let next = self.infer_rhs_value(*value, state, body);
                    self.set_and_notify(
                        state,
                        fold_name(name),
                        next,
                        on_change,
                        on_kill_not_undefined,
                    );
                }
                _ if !self.own_module_vars.is_empty() => {
                    if let Some((base, write_target)) =
                        crate::infer::classify_self_write_target(body, *target)
                    {
                        if !self.base_ruled_out_as_module_self(base, state, body) {
                            match write_target {
                                crate::infer::SelfWriteTarget::Name(var_norm) => {
                                    if self.own_module_vars.contains(&var_norm) {
                                        self.set_and_notify(
                                            state,
                                            Name::new(var_norm.as_str()),
                                            NarrowValue::Opaque(Box::new([])),
                                            on_change,
                                            on_kill_not_undefined,
                                        );
                                    }
                                }
                                crate::infer::SelfWriteTarget::AnyDynamic => {
                                    for &var_norm in &self.own_module_vars {
                                        self.set_and_notify(
                                            state,
                                            Name::new(var_norm.as_str()),
                                            NarrowValue::Opaque(Box::new([])),
                                            on_change,
                                            on_kill_not_undefined,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn base_ruled_out_as_module_self(
        &self,
        base: ExprIdx,
        state: &NarrowState,
        body: &Body,
    ) -> bool {
        match body.expr_idx(base) {
            Expr::New { .. } | Expr::Literal(_) => true,
            Expr::Path(base_name) => state.narrowed.get(&fold_name(base_name)).is_some_and(|v| {
                let arms = match v {
                    NarrowValue::Narrowed(a) | NarrowValue::Base(a) | NarrowValue::Opaque(a) => a,
                    NarrowValue::Unknown => return false,
                };
                !arms.is_empty()
                    && arms.iter().all(|&arm| !crate::infer::type_may_be_module_self(self.db, arm))
            }),
            _ => false,
        }
    }
}

impl Transfer<NarrowState> for NarrowingTransfer<'_> {
    /// The narrowing follows a local: an assignment refused by the platform (unwritable global
    /// property or read-only form property) rebinds nothing, and a write to a writable form
    /// property drops any prior narrowing without substituting the property's type.
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &NarrowState, body: &Body) -> NarrowState {
        if state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        let mut new_state = state.clone();
        self.apply_stmt_in_place(
            Idx::from_raw(stmt_id),
            &mut new_state,
            body,
            true,
            &mut |_, _| {},
            &mut |_| {},
        );
        new_state
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut NarrowState, body: &Body) {
        if state.unreachable {
            return;
        }
        self.apply_stmt_in_place(
            Idx::from_raw(stmt_id),
            state,
            body,
            true,
            &mut |_, _| {},
            &mut |_| {},
        );
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &NarrowState, body: &Body) -> NarrowState {
        if state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        let mut new_state = state.clone();
        if self.dead_headers.contains(&expr_id.to_idx()) {
            return NarrowState::unreachable_bottom();
        }
        if self.syntactic_property_outputs {
            self.forget_property_outputs(body, expr_id.to_idx(), &mut new_state);
        }
        if let Some(names) = self.header_rebound.get(&expr_id.to_idx()) {
            for name in names.iter() {
                self.forget_folded(&mut new_state, name.clone());
            }
        }
        if !self.call_mutable_module_vars.is_empty()
            && self.module_mutating_headers.contains(&expr_id.to_idx())
        {
            for name in &self.call_mutable_module_vars {
                new_state.narrowed.insert(name.clone(), NarrowValue::Opaque(Box::new([])));
            }
        }
        if (!self.call_mutable_module_vars.is_empty() || !self.by_ref_params.is_empty())
            && self.not_undefined_mutating_headers.contains(&expr_id.to_idx())
        {
            for name in &self.call_mutable_module_vars {
                new_state.not_undefined.remove(name);
            }
            for param in &self.by_ref_params {
                new_state.not_undefined.remove(param);
            }
        }
        if self.exception_headers.contains(&expr_id.to_idx()) {
            new_state.exceptional = Some(match &new_state.exceptional {
                Some(prev) => merge_snapshots(prev, &new_state.narrowed, &new_state.not_undefined),
                None => VarSnapshot {
                    narrowed: new_state.narrowed.clone(),
                    not_undefined: new_state.not_undefined.clone(),
                },
            });
        }
        new_state.pending_guard = recognize_guard_callees(expr_id.to_idx(), body)
            .filter(|(_, callees)| {
                !callees
                    .iter()
                    .any(|callee| self.shadowed_guard_callees.contains(&fold_name(callee)))
            })
            .map(|(guard, _)| guard);
        new_state
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &NarrowState) -> NarrowState {
        if !edge_kind.is_executable() || state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        match (edge_kind, state.pending_preproc) {
            (CfgEdgeType::TrueBranch, Some(false)) | (CfgEdgeType::FalseBranch, Some(true)) => {
                return NarrowState::unreachable_bottom();
            }
            _ => {}
        }
        if edge_kind == CfgEdgeType::Exception {
            let Some(exc) = &state.exceptional else {
                return NarrowState::unreachable_bottom();
            };
            return NarrowState {
                narrowed: exc.narrowed.clone(),
                not_undefined: exc.not_undefined.clone(),
                pending_guard: None,
                pending_preproc: None,
                unreachable: false,
                exceptional: None,
                skipped: None,
            };
        }
        if edge_kind == CfgEdgeType::FalseBranch {
            if let Some(skipped) = &state.skipped {
                return NarrowState {
                    narrowed: skipped.narrowed.clone(),
                    not_undefined: skipped.not_undefined.clone(),
                    pending_guard: None,
                    pending_preproc: None,
                    unreachable: false,
                    exceptional: None,
                    skipped: None,
                };
            }
        }
        let mut new_state = NarrowState {
            narrowed: state.narrowed.clone(),
            not_undefined: state.not_undefined.clone(),
            pending_guard: state.pending_guard.clone(),
            pending_preproc: None,
            unreachable: false,
            exceptional: None,
            skipped: None,
        };
        let pending = new_state.pending_guard.take();
        match (edge_kind, pending) {
            (CfgEdgeType::TrueBranch, Some(g)) => self.apply_guard(&mut new_state, &g, true),
            (CfgEdgeType::FalseBranch, Some(g)) => self.apply_guard(&mut new_state, &g, false),
            _ => {}
        }
        new_state
    }

    fn transfer_loop_var_bind(
        &self,
        loop_var: hir_def::BindingId,
        state: &mut NarrowState,
        body: &Body,
    ) {
        if state.unreachable {
            return;
        }
        if self.dead_loop_vars.contains(&loop_var) {
            *state = NarrowState::unreachable_bottom();
            return;
        }
        if self.for_each_loop_vars.contains(&loop_var) {
            state.skipped = Some(VarSnapshot {
                narrowed: state.narrowed.clone(),
                not_undefined: state.not_undefined.clone(),
            });
        }
        self.forget_name(state, &body.binding(loop_var).name);
        if self.exception_loop_vars.contains(&loop_var) {
            state.exceptional = Some(match &state.exceptional {
                Some(prev) => merge_snapshots(prev, &state.narrowed, &state.not_undefined),
                None => VarSnapshot {
                    narrowed: state.narrowed.clone(),
                    not_undefined: state.not_undefined.clone(),
                },
            });
        }
    }

    fn transfer_preproc_condition(
        &self,
        cond: &cfg::PreprocConditionVertex,
        state: &mut NarrowState,
        _body: &Body,
    ) {
        if state.unreachable {
            return;
        }
        let key = (cond.condition_range, cond.directive_range);
        state.pending_preproc = self.preproc_decisions.get(&key).copied().flatten();
    }

    fn follows_possible_failures(&self) -> bool {
        true
    }
}
