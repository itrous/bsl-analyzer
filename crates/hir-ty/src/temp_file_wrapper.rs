//! Interprocedural proof that a project procedure deletes a temporary file passed as an argument.
//!
//! Runs in `hir-ty` over per-method Salsa queries (`method_body_ref`, `method_cfg`, `infer_owner`)
//! so caller diagnostics never depend on whole-module `ModuleBodies`.

use cfg::CfgEdgeType;
use dataflow::{DataflowSolver, Direction, Lattice, Transfer, DEFAULT_MAX_ITERATIONS};
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt};
use hir_def::{BindingId, DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use stdx::case::CaseExt;

use crate::body_flow::BodyFlow;
use crate::call_resolution::{BuiltinCallableId, CallSelection, CandidateId};
use crate::db::HirDatabase;
use crate::infer::{
    argument_passing_in_binding_for_db, infer_owner, CallArgBinding, InferOwnerResult,
};

/// shortcut: at most 64 project procedure bodies are evaluated per caller body; once the budget
/// is reached, further wrapper calls remain unproven and the caller diagnostic stays.
const MAX_FOLLOWED: usize = 64;

/// Variables of `known_vars` handed to a project procedure proven to delete the temporary file
/// named by that argument, keyed by the call expression in `body`.
pub fn deleted_by_wrapper_calls(
    db: &dyn HirDatabase,
    body: &Body,
    inference: &InferOwnerResult,
    known_vars: &FxHashSet<String>,
    is_deletion_call: &dyn Fn(&str) -> bool,
) -> FxHashMap<ExprIdx, FxHashSet<String>> {
    let mut deleted: FxHashMap<ExprIdx, FxHashSet<String>> = FxHashMap::default();
    if known_vars.is_empty() {
        return deleted;
    }

    let bindings = index_call_bindings(inference);
    let mut search = Search {
        db,
        is_deletion_call,
        memo: FxHashMap::default(),
        in_progress: FxHashSet::default(),
        steps: 0,
    };

    for call_idx in unconditional_calls(body) {
        let call = ExprId::from_idx(call_idx);
        let args = call_args(body.expr_idx(call_idx));
        if args.is_empty() {
            continue;
        }
        let Some(binding) = binding_for_call(&bindings, body, call) else {
            continue;
        };
        let targets = selected_user_targets(binding);
        if targets.is_empty() {
            continue;
        }
        for (position, &arg) in args.iter().enumerate() {
            let Expr::Path(name) = body.expr_idx(arg) else { continue };
            let lower = name.as_str().fold_lower();
            if !known_vars.contains(&lower) {
                continue;
            }
            if has_conflicting_sibling_args(
                db, body, &bindings, binding, args, position, &lower, None,
            ) {
                continue;
            }
            if search.targets_delete(&targets, position).0 {
                deleted.entry(call_idx).or_default().insert(lower);
            }
        }
    }

    deleted
}

struct Search<'a, 'db> {
    db: &'db dyn HirDatabase,
    is_deletion_call: &'a dyn Fn(&str) -> bool,
    memo: FxHashMap<(MethodId, usize), bool>,
    in_progress: FxHashSet<(MethodId, usize)>,
    steps: usize,
}

impl Search<'_, '_> {
    /// Returns `(all_delete, depended_on_cycle_or_budget)`.
    fn targets_delete(&mut self, targets: &[MethodId], position: usize) -> (bool, bool) {
        if targets.is_empty() {
            return (false, false);
        }
        let mut dep_cycle = false;
        for &method in targets {
            let (deletes, cycle) = self.deletes(method, position);
            dep_cycle |= cycle;
            if !deletes {
                return (false, dep_cycle);
            }
        }
        (true, dep_cycle)
    }

    fn deletes(&mut self, method: MethodId, position: usize) -> (bool, bool) {
        let key = (method, position);
        if let Some(&known) = self.memo.get(&key) {
            return (known, false);
        }
        if self.in_progress.contains(&key) {
            return (false, true);
        }
        if self.steps >= MAX_FOLLOWED {
            return (false, true);
        }
        self.db.unwind_if_revision_cancelled();
        self.steps += 1;
        self.in_progress.insert(key);
        let (deletes, dep_cycle) = self.body_deletes(method, position);
        self.in_progress.remove(&key);
        if deletes || !dep_cycle {
            self.memo.insert(key, deletes);
        }
        (deletes, dep_cycle)
    }

    fn body_deletes(&mut self, method: MethodId, position: usize) -> (bool, bool) {
        let input = MethodIdInput::new(self.db, method);
        let body = self.db.method_body_ref(input);
        let Some(param_binding) = body.params().nth(position) else {
            return (false, false);
        };
        let param = body.binding(param_binding).name.as_str().fold_lower();

        let owner = DefWithBodyId::Method(method.local_id);
        let inference = infer_owner(self.db, method.module.file_id, owner);
        let bindings = index_call_bindings(&inference);

        let mut deleting_calls = FxHashSet::default();
        let mut try_entry_direct_deletions = FxHashSet::default();
        let mut auxiliary_deletion_calls = FxHashSet::default();
        let mut rebinding_calls = FxHashSet::default();
        let mut dep_cycle = false;

        for (call, expr) in body.exprs_iter() {
            let args = call_args(expr);
            if args.is_empty() {
                continue;
            }
            let call_idx = call.to_idx();
            let binding = binding_for_call(&bindings, body, call);
            if binding.is_some_and(|b| b.in_dead_branch) {
                continue;
            }
            let rejected = binding.is_some_and(|b| {
                matches!(b.candidate.resolution.selection, CallSelection::Rejected(_))
            });

            let path = called_path(body, call_idx);
            if !rejected && (self.is_deletion_call)(&path) {
                let source_only = platform_move_source_param_index(binding);
                let deletes_param = match source_only {
                    Some(idx) => args.get(idx).is_some_and(|&arg| is_var(body, arg, &param)),
                    None => args.iter().any(|&arg| is_var(body, arg, &param)),
                };
                if deletes_param {
                    deleting_calls.insert(call_idx);
                    if args.iter().all(|&arg| is_simple_non_throwing_arg(body, arg)) {
                        try_entry_direct_deletions.insert(call_idx);
                    }
                    continue;
                }
                let mentions_move_destination = source_only.is_some_and(|src_idx| {
                    args.iter()
                        .enumerate()
                        .any(|(idx, &arg)| idx != src_idx && expr_mentions_var(body, arg, &param))
                });
                let args_are_pure = args.iter().all(|&arg| is_pure_path_expr(body, arg));
                if !mentions_move_destination && args_are_pure {
                    auxiliary_deletion_calls.insert(call_idx);
                }
            }

            let mut call_deletes_param = false;
            if let Some(binding) = binding {
                let targets = selected_user_targets(binding);
                if !targets.is_empty() {
                    for (arg_pos, &arg) in args.iter().enumerate() {
                        if !is_var(body, arg, &param) {
                            continue;
                        }
                        if has_conflicting_sibling_args(
                            self.db,
                            body,
                            &bindings,
                            binding,
                            args,
                            arg_pos,
                            &param,
                            Some((method, position)),
                        ) {
                            continue;
                        }
                        let (deletes, cycle) = self.targets_delete(&targets, arg_pos);
                        dep_cycle |= cycle;
                        if deletes {
                            call_deletes_param = true;
                            break;
                        }
                    }
                }
            }
            if call_deletes_param {
                deleting_calls.insert(call_idx);
                continue;
            }

            // Non-deletion call: check whether passing `param` bare may rebind it by reference.
            for (arg_pos, &arg) in args.iter().enumerate() {
                if !is_var(body, arg, &param) {
                    continue;
                }
                if call_may_rebind_param(self.db, binding, arg_pos, Some((method, position))) {
                    rebinding_calls.insert(call_idx);
                    break;
                }
            }
        }

        if deleting_calls.is_empty() {
            return (false, dep_cycle);
        }

        let cfg = BodyFlow::for_method(self.db, input, body).cfg(self.db);
        let exit_block = cfg.exit();
        let transfer = WrapperTransfer {
            param,
            deleting_calls,
            try_entry_direct_deletions,
            auxiliary_deletion_calls,
            rebinding_calls,
        };
        let mut solver = DataflowSolver::new(cfg, Arc::as_ref(body).clone(), transfer);
        solver.set_direction(Direction::Forward);
        solver.set_bottom_factory(WrapperParamState::bottom);
        solver.set_initial_state(WrapperParamState::pending());
        solver.set_max_iterations(DEFAULT_MAX_ITERATIONS);
        let Some(result) = solver.solve() else {
            return (false, dep_cycle);
        };
        if !result.converged() {
            return (false, dep_cycle);
        }
        let Some(exit) = result.block_out(exit_block) else {
            return (false, dep_cycle);
        };
        (exit.proves_deletion(), dep_cycle)
    }
}

fn call_may_rebind_param(
    db: &dyn HirDatabase,
    binding: Option<&CallArgBinding>,
    arg_pos: usize,
    current_self: Option<(MethodId, usize)>,
) -> bool {
    let Some(binding) = binding else {
        // Unresolved call: in BSL parameters default to by-reference, so it may rebind.
        return true;
    };
    if let Some(candidate) = binding.candidate.resolution.selection.sole_candidate() {
        match candidate {
            CandidateId::User { method, .. } => {
                let target = MethodId::from(method);
                if current_self == Some((target, arg_pos)) {
                    // Direct self-recursion on the same parameter adds no rebind on its own.
                    return false;
                }
                return argument_passing_in_binding_for_db(db, binding, arg_pos)
                    != Some(bsl_platform::ParamPassing::ByVal);
            }
            CandidateId::Platform { .. } | CandidateId::Builtin { .. } => {
                return argument_passing_in_binding_for_db(db, binding, arg_pos)
                    == Some(bsl_platform::ParamPassing::ByRef);
            }
            CandidateId::FunctionValue => return true,
        }
    }
    argument_passing_in_binding_for_db(db, binding, arg_pos)
        != Some(bsl_platform::ParamPassing::ByVal)
}

/// True when another argument of the same call either aliases `var_lower` through a non-`ByVal`
/// parameter (e.g. `Убрать(Имя, Имя)`) or calls a helper that may rebind `var_lower` by reference.
#[allow(clippy::too_many_arguments)] // All inputs describe one call site and its binding table.
fn has_conflicting_sibling_args(
    db: &dyn HirDatabase,
    body: &Body,
    bindings: &FxHashMap<ExprId, &CallArgBinding>,
    call_binding: &CallArgBinding,
    args: &[ExprIdx],
    position: usize,
    var_lower: &str,
    current_self: Option<(MethodId, usize)>,
) -> bool {
    let target_by_val = argument_passing_in_binding_for_db(db, call_binding, position)
        == Some(bsl_platform::ParamPassing::ByVal);
    for (other_pos, &other_arg) in args.iter().enumerate() {
        if other_pos == position {
            continue;
        }
        if is_var(body, other_arg, var_lower) {
            let other_by_val = argument_passing_in_binding_for_db(db, call_binding, other_pos)
                == Some(bsl_platform::ParamPassing::ByVal);
            if !target_by_val && !other_by_val {
                return true;
            }
        }
        let nested_rebind = any_expr_in(body, other_arg, &mut |sub| {
            let sub_args = call_args(body.expr_idx(sub));
            if sub_args.is_empty() {
                return false;
            }
            let sub_binding = binding_for_call(bindings, body, ExprId::from_idx(sub));
            sub_args.iter().enumerate().any(|(sub_pos, &sub_arg)| {
                is_var(body, sub_arg, var_lower)
                    && call_may_rebind_param(db, sub_binding, sub_pos, current_self)
            })
        });
        if nested_rebind {
            return true;
        }
    }
    false
}

/// Bitset of abstract path states for the tracked parameter inside a wrapper body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct WrapperParamState(u8);

impl WrapperParamState {
    const PENDING: u8 = 1 << 0;
    const PENDING_USED: u8 = 1 << 1;
    const DELETED_NORMAL: u8 = 1 << 2;
    const DELETED_IN_HANDLER: u8 = 1 << 3;
    const USED_AFTER_DELETE: u8 = 1 << 4;
    const EXCEPTION_FAILED: u8 = 1 << 5;
    const REBOUND: u8 = 1 << 6;

    const fn bottom() -> Self {
        Self(0)
    }

    const fn pending() -> Self {
        Self(Self::PENDING)
    }

    const fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn on_delete(&mut self) {
        if self.is_empty() {
            return;
        }
        let mut next = 0u8;
        if self.0
            & (Self::PENDING | Self::PENDING_USED | Self::USED_AFTER_DELETE | Self::DELETED_NORMAL)
            != 0
        {
            next |= Self::DELETED_NORMAL;
        }
        if self.0 & (Self::EXCEPTION_FAILED | Self::DELETED_IN_HANDLER) != 0 {
            next |= Self::DELETED_IN_HANDLER;
        }
        if self.0 & Self::REBOUND != 0 {
            next |= Self::REBOUND;
        }
        self.0 = next;
    }

    fn on_mention(&mut self) {
        if self.is_empty() {
            return;
        }
        let mut next = self.0 & !(Self::PENDING | Self::DELETED_NORMAL | Self::DELETED_IN_HANDLER);
        if self.0 & Self::PENDING != 0 {
            next |= Self::PENDING_USED;
        }
        if self.0 & (Self::DELETED_NORMAL | Self::DELETED_IN_HANDLER) != 0 {
            next |= Self::USED_AFTER_DELETE;
        }
        self.0 = next;
    }

    fn on_mention_after_delete(&mut self) {
        if self.0 & (Self::DELETED_NORMAL | Self::DELETED_IN_HANDLER) != 0 {
            self.0 &= !(Self::DELETED_NORMAL | Self::DELETED_IN_HANDLER);
            self.0 |= Self::USED_AFTER_DELETE;
        }
    }

    fn on_rebind(&mut self) {
        if !self.is_empty() {
            self.0 = Self::REBOUND;
        }
    }

    fn on_exception_edge(self) -> Self {
        if self.is_empty() {
            return self;
        }
        let mut next = self.0 & !(Self::PENDING | Self::PENDING_USED);
        if self.0 & (Self::PENDING | Self::PENDING_USED) != 0 {
            next |= Self::EXCEPTION_FAILED;
        }
        Self(next)
    }

    const fn proves_deletion(self) -> bool {
        let has_normal_delete = (self.0 & Self::DELETED_NORMAL) != 0;
        let has_failure = (self.0
            & (Self::PENDING_USED
                | Self::USED_AFTER_DELETE
                | Self::EXCEPTION_FAILED
                | Self::REBOUND))
            != 0;
        has_normal_delete && !has_failure
    }
}

impl Lattice for WrapperParamState {
    fn join(&self, other: &Self) -> Self {
        Self(self.0 | other.0)
    }

    fn join_in_place(&mut self, other: &Self) {
        self.0 |= other.0;
    }
}

struct WrapperTransfer {
    param: String,
    deleting_calls: FxHashSet<ExprIdx>,
    try_entry_direct_deletions: FxHashSet<ExprIdx>,
    auxiliary_deletion_calls: FxHashSet<ExprIdx>,
    rebinding_calls: FxHashSet<ExprIdx>,
}

impl WrapperTransfer {
    fn apply_value(&self, body: &Body, value: ExprIdx, state: &mut WrapperParamState) {
        if state.is_empty() {
            return;
        }
        let inner = unwrap_await(body, value);
        if self.deleting_calls.contains(&inner) && !self.expr_has_rebind(body, value) {
            state.on_delete();
            return;
        }
        if self.expr_has_rebind(body, value) {
            state.on_rebind();
            return;
        }
        if self.expr_mentions_var_outside_aux(body, value) {
            state.on_mention();
        }
    }

    fn expr_has_rebind(&self, body: &Body, expr: ExprIdx) -> bool {
        any_expr_in(body, expr, &mut |e| self.rebinding_calls.contains(&e))
    }

    fn expr_mentions_var_outside_aux(&self, body: &Body, root: ExprIdx) -> bool {
        if self.auxiliary_deletion_calls.contains(&root) {
            return false;
        }
        if is_var(body, root, &self.param) {
            return true;
        }
        let mut found = false;
        for_each_expr_child(body, root, &mut |child| {
            if !found && self.expr_mentions_var_outside_aux(body, child) {
                found = true;
            }
        });
        found
    }
}

impl Transfer<WrapperParamState> for WrapperTransfer {
    fn follows_possible_failures(&self) -> bool {
        true
    }

    fn transfer_stmt(
        &self,
        stmt_id: RawIdx,
        state: &WrapperParamState,
        body: &Body,
    ) -> WrapperParamState {
        let mut next = *state;
        if next.is_empty() {
            return next;
        }
        match body.stmt(StmtId::from_raw(stmt_id)) {
            Stmt::Execute { .. } => next.on_rebind(),
            Stmt::Assign { target, value } => {
                self.apply_value(body, *value, &mut next);
                if is_var(body, *target, &self.param) || self.expr_has_rebind(body, *target) {
                    next.on_rebind();
                } else if expr_mentions_var(body, *target, &self.param) {
                    next.on_mention();
                }
            }
            Stmt::Expr(value)
            | Stmt::Return { value: Some(value) }
            | Stmt::Raise { value: Some(value) } => {
                self.apply_value(body, *value, &mut next);
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.apply_value(body, *event, &mut next);
                self.apply_value(body, *handler, &mut next);
            }
            Stmt::VarDecl { .. }
            | Stmt::If(_)
            | Stmt::PreprocIf(_)
            | Stmt::While { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::Try { .. }
            | Stmt::Return { value: None }
            | Stmt::Raise { value: None }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
        next
    }

    fn transfer_expr(
        &self,
        expr_id: ExprId,
        state: &WrapperParamState,
        body: &Body,
    ) -> WrapperParamState {
        let mut next = *state;
        if next.is_empty() {
            return next;
        }
        let value = expr_id.to_idx();
        let inner = unwrap_await(body, value);
        if self.deleting_calls.contains(&inner) && !self.expr_has_rebind(body, value) {
            next.on_delete();
        } else if self.expr_has_rebind(body, value) {
            next.on_rebind();
        } else if self.expr_mentions_var_outside_aux(body, value) {
            next.on_mention_after_delete();
        }
        next
    }

    fn transfer_loop_var_bind(
        &self,
        loop_var: BindingId,
        state: &mut WrapperParamState,
        body: &Body,
    ) {
        if body.binding(loop_var).name.as_str().fold_lower() == self.param {
            state.on_rebind();
        }
    }

    fn transfer_try_entry(&self, try_stmt: StmtId, state: &mut WrapperParamState, body: &Body) {
        if state.is_empty() {
            return;
        }
        let Stmt::Try { body: protected, .. } = body.stmt(try_stmt) else { return };
        let Some(&first) = protected.first() else { return };
        let Stmt::Expr(call) = body.stmt_idx(first) else { return };
        let inner = unwrap_await(body, *call);
        if self.try_entry_direct_deletions.contains(&inner) {
            state.on_delete();
        }
    }

    fn transfer_edge(
        &self,
        edge_kind: CfgEdgeType,
        state: &WrapperParamState,
    ) -> WrapperParamState {
        match edge_kind {
            CfgEdgeType::Unexecutable => WrapperParamState::bottom(),
            CfgEdgeType::Exception => state.on_exception_edge(),
            CfgEdgeType::Unconditional | CfgEdgeType::TrueBranch | CfgEdgeType::FalseBranch => {
                *state
            }
        }
    }
}

/// Calls that are evaluated unconditionally whenever their enclosing statement or condition runs
/// (skipping branches of `?(...)` and the right-hand side of short-circuit `И`/`ИЛИ`).
fn unconditional_calls(body: &Body) -> Vec<ExprIdx> {
    let mut out = Vec::new();
    for (stmt_id, stmt) in body.stmts_iter() {
        for_each_stmt_expr_root(body, stmt_id.to_idx(), &mut |root| {
            collect_unconditional_calls_in_expr(body, root, &mut out);
        });
        match stmt {
            Stmt::While { condition: e, .. } | Stmt::ForEach { collection: e, .. } => {
                collect_unconditional_calls_in_expr(body, *e, &mut out);
            }
            Stmt::For { from, to, .. } => {
                collect_unconditional_calls_in_expr(body, *from, &mut out);
                collect_unconditional_calls_in_expr(body, *to, &mut out);
            }
            Stmt::If(branches) => {
                collect_unconditional_calls_in_expr(body, branches.condition, &mut out);
                for &(cond, _) in branches.elsif_branches.iter() {
                    collect_unconditional_calls_in_expr(body, cond, &mut out);
                }
            }
            _ => {}
        }
    }
    out
}

fn collect_unconditional_calls_in_expr(body: &Body, expr: ExprIdx, out: &mut Vec<ExprIdx>) {
    match body.expr_idx(expr) {
        Expr::Call { callee, args } => {
            out.push(expr);
            collect_unconditional_calls_in_expr(body, *callee, out);
            for &arg in args.iter() {
                collect_unconditional_calls_in_expr(body, arg, out);
            }
        }
        Expr::MethodCall { receiver, args, .. } => {
            out.push(expr);
            collect_unconditional_calls_in_expr(body, *receiver, out);
            for &arg in args.iter() {
                collect_unconditional_calls_in_expr(body, arg, out);
            }
        }
        Expr::Ternary { condition, .. } => {
            collect_unconditional_calls_in_expr(body, *condition, out);
        }
        Expr::BinaryOp { lhs, op: BinaryOp::And | BinaryOp::Or, .. } => {
            collect_unconditional_calls_in_expr(body, *lhs, out);
        }
        _ => {
            for_each_expr_child(body, expr, &mut |child| {
                collect_unconditional_calls_in_expr(body, child, out);
            });
        }
    }
}

fn index_call_bindings(inference: &InferOwnerResult) -> FxHashMap<ExprId, &CallArgBinding> {
    inference.call_arg_bindings().iter().map(|binding| (binding.call_expr, binding)).collect()
}

fn binding_for_call<'a>(
    bindings: &FxHashMap<ExprId, &'a CallArgBinding>,
    body: &Body,
    call: ExprId,
) -> Option<&'a CallArgBinding> {
    if let Some(&binding) = bindings.get(&call) {
        return Some(binding);
    }
    if let Expr::Call { callee, .. } = body.expr(call) {
        return bindings.get(&ExprId::from_idx(*callee)).copied();
    }
    None
}

/// Project methods that `binding` settles on. Returns empty when the call is in a dead `#Если`
/// branch, rejected, or may reach a non-user target (platform/builtin/function value).
fn selected_user_targets(binding: &CallArgBinding) -> Vec<MethodId> {
    if binding.in_dead_branch {
        return Vec::new();
    }
    let mut methods = Vec::new();
    match &binding.candidate.resolution.selection {
        CallSelection::Unique { candidate } => {
            if let CandidateId::User { method, .. } = candidate {
                methods.push(MethodId::from(*method));
            }
        }
        CallSelection::Ambiguous { candidates } => {
            for candidate in candidates.iter() {
                let CandidateId::User { method, .. } = candidate else {
                    return Vec::new();
                };
                let method_id = MethodId::from(*method);
                if !methods.contains(&method_id) {
                    methods.push(method_id);
                }
            }
        }
        CallSelection::Rejected(_) => {}
    }
    methods
}

fn platform_move_source_param_index(binding: Option<&CallArgBinding>) -> Option<usize> {
    let binding = binding?;
    let global_id = match &binding.candidate.resolution.selection {
        CallSelection::Unique {
            candidate: CandidateId::Builtin { callable: BuiltinCallableId::PlatformGlobal(id), .. },
        } => *id,
        CallSelection::Ambiguous { candidates } => {
            let mut ids = candidates.iter().map(|c| match c {
                CandidateId::Builtin {
                    callable: BuiltinCallableId::PlatformGlobal(id), ..
                } => Some(*id),
                _ => None,
            });
            let first = ids.next()??;
            if ids.all(|id| id == Some(first)) {
                first
            } else {
                return None;
            }
        }
        _ => return None,
    };
    bsl_platform::PlatformData::instance()
        .global_function_by_id(global_id)
        .and_then(bsl_platform::GlobalFunction::move_source_param_index)
}

fn call_args(expr: &Expr) -> &[ExprIdx] {
    match expr {
        Expr::Call { args, .. } | Expr::MethodCall { args, .. } => args,
        _ => &[],
    }
}

fn called_path(body: &Body, call: ExprIdx) -> String {
    match body.expr_idx(call) {
        Expr::Call { callee, .. } => extract_call_path(body, *callee),
        Expr::MethodCall { method, .. } => method.as_str().to_string(),
        _ => String::new(),
    }
}

fn extract_call_path(body: &Body, callee: ExprIdx) -> String {
    match body.expr_idx(callee) {
        Expr::Path(name) => name.as_str().to_string(),
        Expr::Field { base, field } => {
            let base_path = extract_call_path(body, *base);
            if base_path.is_empty() {
                field.as_str().to_string()
            } else {
                format!("{}.{}", base_path, field.as_str())
            }
        }
        _ => String::new(),
    }
}

fn unwrap_await(body: &Body, mut expr: ExprIdx) -> ExprIdx {
    while let Expr::Await { expr: inner } = body.expr_idx(expr) {
        expr = *inner;
    }
    expr
}

fn is_var(body: &Body, expr: ExprIdx, var_lower: &str) -> bool {
    matches!(body.expr_idx(expr), Expr::Path(name) if name.as_str().fold_lower() == var_lower)
}

fn is_simple_non_throwing_arg(body: &Body, expr: ExprIdx) -> bool {
    matches!(body.expr_idx(expr), Expr::Path(_) | Expr::Literal(_) | Expr::Missing)
}

fn is_pure_path_expr(body: &Body, expr: ExprIdx) -> bool {
    !any_expr_in(body, expr, &mut |e| {
        matches!(
            body.expr_idx(e),
            Expr::Call { .. } | Expr::MethodCall { .. } | Expr::New { .. } | Expr::Await { .. }
        )
    })
}

fn expr_mentions_var(body: &Body, expr: ExprIdx, var_lower: &str) -> bool {
    any_expr_in(body, expr, &mut |e| is_var(body, e, var_lower))
}

fn any_expr_in(body: &Body, root: ExprIdx, pred: &mut impl FnMut(ExprIdx) -> bool) -> bool {
    if pred(root) {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, root, &mut |child| {
        if !found && any_expr_in(body, child, pred) {
            found = true;
        }
    });
    found
}
