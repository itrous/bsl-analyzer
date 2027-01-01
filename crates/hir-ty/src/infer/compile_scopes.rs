use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CompileEnvScope {
    // This compact projection records which environments compile a statement, plus the
    // consistent `(env, server_mode)` and mobile valuations that admit it.
    pub(super) definite: hir_def::execution_env::EnvFlags,
    pub(super) possible: Option<hir_def::execution_env::EnvFlags>,
    pub(super) server_true: hir_def::execution_env::EnvFlags,
    pub(super) server_false: hir_def::execution_env::EnvFlags,
    pub(super) definite_mobile: u8,
    pub(super) mobile: u8,
    pub(super) dead_mode: bool,
}

impl CompileEnvScope {
    pub(super) fn may_overlap(self, other: Self) -> bool {
        if self.dead_mode || other.dead_mode {
            return false;
        }
        let mobile_overlaps = (self.mobile & other.mobile) != 0;
        let envs_overlap = self.definite.intersects(other.definite)
            || mobile_overlaps
            || match (self.possible, other.possible) {
                (Some(left), Some(right)) => left.intersects(right),
                _ => true,
            };
        if !envs_overlap {
            return false;
        }
        let self_has_modes =
            !(self.server_true.is_empty() && self.server_false.is_empty() && self.mobile == 0);
        let other_has_modes =
            !(other.server_true.is_empty() && other.server_false.is_empty() && other.mobile == 0);
        if self_has_modes && other_has_modes {
            self.server_true.intersects(other.server_true)
                || self.server_false.intersects(other.server_false)
                || mobile_overlaps
        } else {
            true
        }
    }

    pub(super) fn unknown() -> Self {
        Self {
            definite: hir_def::execution_env::EnvFlags::EMPTY,
            possible: None,
            server_true: hir_def::execution_env::EnvFlags::EMPTY,
            server_false: hir_def::execution_env::EnvFlags::EMPTY,
            definite_mobile: 0,
            mobile: 0,
            dead_mode: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct BodyNameOwnership {
    pub(super) body_binding_shadows: bool,
    pub(super) scope_sensitive: bool,
    pub(super) assigned_in_body: bool,
    pub(super) bodywide_local: bool,
}

#[derive(Default)]
pub(super) struct BodyCompileScopes {
    pub(super) server_mode: Option<bool>,
    pub(super) preproc_choices: Option<FxHashMap<hir_def::LocalRange, bool>>,
    pub(super) assignments: FxHashMap<NormName, Vec<StmtId>>,
    pub(super) bindings: FxHashMap<NormName, Vec<StmtId>>,
    pub(super) statements: FxHashMap<StmtId, CompileEnvScope>,
    pub(super) has_try: bool,
}

#[derive(Clone, Copy)]
pub(super) struct PreprocBranchState {
    pub(super) definite: hir_def::execution_env::EnvFlags,
    pub(super) possible: hir_def::execution_env::EnvFlags,
    pub(super) possible_known: bool,
    pub(super) server_true: hir_def::execution_env::EnvFlags,
    pub(super) server_false: hir_def::execution_env::EnvFlags,
    pub(super) definite_mobile: u8,
    pub(super) mobile: u8,
    pub(super) in_dead_branch: bool,
    pub(super) in_dead_mode: bool,
}

/// Steps one `#Если`/`#ИначеЕсли`/`#Иначе` chain with a single dead-branch rule
/// shared by pre-pass scope collection and inference traversal.
pub(super) struct PreprocBranchCursor {
    pub(super) parent_possible_known: bool,
    pub(super) parent_has_modes: bool,
    pub(super) all_prior_modelled: bool,
    pub(super) parent_dead: bool,
    pub(super) parent_dead_mode: bool,
    pub(super) remaining_definite: hir_def::execution_env::EnvFlags,
    pub(super) remaining_possible: hir_def::execution_env::EnvFlags,
    pub(super) remaining_server_true: hir_def::execution_env::EnvFlags,
    pub(super) remaining_server_false: hir_def::execution_env::EnvFlags,
    pub(super) remaining_definite_mobile: u8,
    pub(super) remaining_mobile: u8,
}

impl PreprocBranchCursor {
    pub(super) fn from_state(state: PreprocBranchState) -> Self {
        Self {
            parent_possible_known: state.possible_known,
            parent_has_modes: !(state.server_true.is_empty()
                && state.server_false.is_empty()
                && state.mobile == 0),
            all_prior_modelled: true,
            parent_dead: state.in_dead_branch,
            parent_dead_mode: state.in_dead_mode,
            remaining_definite: state.definite,
            remaining_possible: state.possible,
            remaining_server_true: state.server_true,
            remaining_server_false: state.server_false,
            remaining_definite_mobile: state.definite_mobile,
            remaining_mobile: state.mobile,
        }
    }

    pub(super) fn enter_in_mode(
        &mut self,
        condition: Option<&hir_def::preproc_condition::PreprocCondition>,
        server: Option<bool>,
    ) -> PreprocBranchState {
        use hir_def::execution_env::EnvFlags;

        let (
            definite,
            possible,
            server_true,
            server_false,
            definite_mobile,
            mobile,
            contradiction,
            modelled,
        ) = match condition {
            Some(cond) => {
                let (definite_mobile, mobile) = cond.narrow_mobile_branch(
                    &mut self.remaining_definite_mobile,
                    &mut self.remaining_mobile,
                );
                (
                    cond.narrow_in_mode(&mut self.remaining_definite, server),
                    cond.possible_in_mode(&mut self.remaining_possible, server),
                    cond.possible_branch_in_mode(&mut self.remaining_server_true, true),
                    cond.possible_branch_in_mode(&mut self.remaining_server_false, false),
                    definite_mobile,
                    mobile,
                    cond.is_contradiction(),
                    cond.is_mode_modelled(),
                )
            }
            // A branch without a lowered condition (broken alignment) poisons
            // the rest of the chain, including `#Иначе`.
            None => {
                self.remaining_definite = EnvFlags::EMPTY;
                self.remaining_definite_mobile = 0;
                (
                    EnvFlags::EMPTY,
                    self.remaining_possible,
                    self.remaining_server_true,
                    self.remaining_server_false,
                    0,
                    self.remaining_mobile,
                    false,
                    false,
                )
            }
        };
        self.all_prior_modelled &= modelled;
        // `contradiction` covers a body whose environment is unknown: a
        // condition false under every valuation of its symbols
        // (`Сервер И Не Сервер`) is dropped whatever the environment.
        let in_dead_branch = self.parent_dead
            || contradiction
            || (self.parent_possible_known && possible.is_empty() && mobile == 0);
        // Track nested server-mode impossibility separately so pre-existing
        // arity diagnostics keep their contract while checked-receiver narrowing
        // skips branches unreachable under every consistent `(env, server)` mode.
        let in_dead_mode = self.parent_dead_mode
            || in_dead_branch
            || (self.parent_has_modes
                && modelled
                && server_true.is_empty()
                && server_false.is_empty()
                && mobile == 0);
        PreprocBranchState {
            definite,
            possible,
            possible_known: self.parent_possible_known,
            server_true,
            server_false,
            definite_mobile,
            mobile,
            in_dead_branch,
            in_dead_mode,
        }
    }

    // A choice is forced only when one exit is impossible in every
    // environment that reaches this condition. Keep both exits otherwise.
    pub(super) fn record_choice(
        &self,
        range: hir_def::LocalRange,
        branch: PreprocBranchState,
        scopes: &mut BodyCompileScopes,
    ) {
        let rest_dead = self.enter_else().in_dead_branch;
        if rest_dead != branch.in_dead_branch {
            if let Some(choices) = &mut scopes.preproc_choices {
                choices.insert(range, rest_dead);
            }
        }
    }

    pub(super) fn enter_else(&self) -> PreprocBranchState {
        // `#Иначе` of a dropped branch is live: nothing it follows was
        // compiled, so it takes whatever is left.
        let in_dead_branch = self.parent_dead
            || (self.parent_possible_known
                && self.remaining_possible.is_empty()
                && self.remaining_mobile == 0);
        let in_dead_mode = self.parent_dead_mode
            || in_dead_branch
            || (self.parent_has_modes
                && self.all_prior_modelled
                && self.remaining_server_true.is_empty()
                && self.remaining_server_false.is_empty()
                && self.remaining_mobile == 0);
        PreprocBranchState {
            definite: self.remaining_definite,
            possible: self.remaining_possible,
            possible_known: self.parent_possible_known,
            server_true: self.remaining_server_true,
            server_false: self.remaining_server_false,
            definite_mobile: self.remaining_definite_mobile,
            mobile: self.remaining_mobile,
            in_dead_branch,
            in_dead_mode,
        }
    }
}

pub(super) fn collect_body_compile_scopes(
    body: &Body,
    stmts: &[StmtIdx],
    state: PreprocBranchState,
    scopes: &mut BodyCompileScopes,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if !state.in_dead_branch {
            scopes.statements.insert(
                stmt_id,
                CompileEnvScope {
                    definite: state.definite,
                    possible: state.possible_known.then_some(state.possible),
                    server_true: state.server_true,
                    server_false: state.server_false,
                    definite_mobile: state.definite_mobile,
                    mobile: state.mobile,
                    dead_mode: state.in_dead_mode,
                },
            );
        }

        match body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, .. } => {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    let key = NormName::intern(name.as_str());
                    scopes.assignments.entry(key).or_default().push(stmt_id);
                }
            }
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let name = &body.binding_idx(binding).name;
                    scopes
                        .bindings
                        .entry(NormName::intern(name.as_str()))
                        .or_default()
                        .push(stmt_id);
                }
            }
            Stmt::If(if_stmt) => {
                collect_body_compile_scopes(body, &if_stmt.then_branch, state, scopes);
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_body_compile_scopes(body, branch, state, scopes);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_body_compile_scopes(body, branch, state, scopes);
                }
            }
            Stmt::PreprocIf(preproc) => {
                let mut cursor = PreprocBranchCursor::from_state(state);
                let branch_state =
                    cursor.enter_in_mode(Some(&preproc.condition), scopes.server_mode);
                cursor.record_choice(preproc.condition_range, branch_state, scopes);
                collect_body_compile_scopes(body, &preproc.then_branch, branch_state, scopes);
                for (idx, (range, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    let branch_state =
                        cursor.enter_in_mode(preproc.elsif_conditions.get(idx), scopes.server_mode);
                    cursor.record_choice(*range, branch_state, scopes);
                    collect_body_compile_scopes(body, branch, branch_state, scopes);
                }
                if let Some(branch) = &preproc.else_branch {
                    let branch_state = cursor.enter_else();
                    collect_body_compile_scopes(body, branch, branch_state, scopes);
                }
            }
            Stmt::While { body: nested, .. } => {
                collect_body_compile_scopes(body, nested, state, scopes);
            }
            Stmt::For { var, body: nested, .. } | Stmt::ForEach { var, body: nested, .. } => {
                let name = &body.binding_idx(*var).name;
                scopes.bindings.entry(NormName::intern(name.as_str())).or_default().push(stmt_id);
                collect_body_compile_scopes(body, nested, state, scopes);
            }
            Stmt::Try { body: protected, except } => {
                scopes.has_try = true;
                collect_body_compile_scopes(body, protected, state, scopes);
                collect_body_compile_scopes(body, except, state, scopes);
            }
            _ => {}
        }
    }
}

pub(super) fn find_enclosing_stmts_for_targets(
    body: &Body,
    stmts: &[StmtIdx],
    targets: &FxHashSet<ExprId>,
    out: &mut FxHashMap<ExprId, StmtId>,
) {
    for &stmt_idx in stmts {
        if out.len() == targets.len() {
            return;
        }
        let stmt_id = StmtId::from_idx(stmt_idx);
        match body.stmt_idx(stmt_idx) {
            Stmt::Expr(expr) => find_target_exprs(body, *expr, stmt_id, targets, out),
            Stmt::Assign { target, value } => {
                find_target_exprs(body, *target, stmt_id, targets, out);
                find_target_exprs(body, *value, stmt_id, targets, out);
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    find_target_exprs(body, *expr, stmt_id, targets, out);
                }
            }
            Stmt::Execute { expr } => find_target_exprs(body, *expr, stmt_id, targets, out),
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                find_target_exprs(body, *event, stmt_id, targets, out);
                find_target_exprs(body, *handler, stmt_id, targets, out);
            }
            Stmt::If(if_stmt) => {
                find_target_exprs(body, if_stmt.condition, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, &if_stmt.then_branch, targets, out);
                for (cond, branch) in if_stmt.elsif_branches.iter() {
                    find_target_exprs(body, *cond, stmt_id, targets, out);
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
            }
            Stmt::PreprocIf(preproc) => {
                find_enclosing_stmts_for_targets(body, &preproc.then_branch, targets, out);
                for (_, _, branch) in preproc.elsif_branches.iter() {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
                if let Some(branch) = &preproc.else_branch {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
            }
            Stmt::While { condition, body: nested } => {
                find_target_exprs(body, *condition, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::For { from, to, body: nested, .. } => {
                find_target_exprs(body, *from, stmt_id, targets, out);
                find_target_exprs(body, *to, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::ForEach { collection, body: nested, .. } => {
                find_target_exprs(body, *collection, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::Try { body: protected, except } => {
                find_enclosing_stmts_for_targets(body, protected, targets, out);
                find_enclosing_stmts_for_targets(body, except, targets, out);
            }
            Stmt::VarDecl { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
    }
}

pub(super) fn find_target_exprs(
    body: &Body,
    expr: ExprIdx,
    stmt_id: StmtId,
    targets: &FxHashSet<ExprId>,
    out: &mut FxHashMap<ExprId, StmtId>,
) {
    if out.len() == targets.len() {
        return;
    }
    let expr_id = ExprId::from_idx(expr);
    if targets.contains(&expr_id) {
        out.entry(expr_id).or_insert(stmt_id);
    }
    match body.expr_idx(expr) {
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => {}
        Expr::BinaryOp { lhs, rhs, .. } => {
            find_target_exprs(body, *lhs, stmt_id, targets, out);
            find_target_exprs(body, *rhs, stmt_id, targets, out);
        }
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => {
            find_target_exprs(body, *expr, stmt_id, targets, out);
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            find_target_exprs(body, *condition, stmt_id, targets, out);
            find_target_exprs(body, *then_expr, stmt_id, targets, out);
            find_target_exprs(body, *else_expr, stmt_id, targets, out);
        }
        Expr::Call { callee, args } => {
            find_target_exprs(body, *callee, stmt_id, targets, out);
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
        Expr::MethodCall { receiver, args, .. } => {
            find_target_exprs(body, *receiver, stmt_id, targets, out);
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
        Expr::Index { base, index } => {
            find_target_exprs(body, *base, stmt_id, targets, out);
            find_target_exprs(body, *index, stmt_id, targets, out);
        }
        Expr::Field { base, .. } => {
            find_target_exprs(body, *base, stmt_id, targets, out);
        }
        Expr::New { args, .. } | Expr::Array(args) => {
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
    }
}

pub(super) fn collect_dead_stmts_in_order(
    body: &Body,
    stmts: &[StmtIdx],
    live_scopes: &FxHashMap<StmtId, CompileEnvScope>,
    dead: &mut Vec<StmtId>,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if !live_scopes.contains_key(&stmt_id) {
            dead.push(stmt_id);
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                collect_dead_stmts_in_order(body, &if_stmt.then_branch, live_scopes, dead);
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
            }
            Stmt::PreprocIf(preproc) => {
                collect_dead_stmts_in_order(body, &preproc.then_branch, live_scopes, dead);
                for (_, _, branch) in preproc.elsif_branches.iter() {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
                if let Some(branch) = &preproc.else_branch {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
            }
            Stmt::While { body: nested, .. }
            | Stmt::For { body: nested, .. }
            | Stmt::ForEach { body: nested, .. } => {
                collect_dead_stmts_in_order(body, nested, live_scopes, dead);
            }
            Stmt::Try { body: protected, except } => {
                collect_dead_stmts_in_order(body, protected, live_scopes, dead);
                collect_dead_stmts_in_order(body, except, live_scopes, dead);
            }
            _ => {}
        }
    }
}

pub(super) fn collect_property_out_targets(body: &Body) -> FxHashSet<NormName> {
    let mut out = FxHashSet::default();
    for (expr_id, _) in body.exprs_iter() {
        if let Some((_, output, _)) =
            crate::structure_keys::property_out_arg(body, expr_id.to_idx())
        {
            out.insert(NormName::intern(output.as_str()));
        }
    }
    out
}

/// Visible module-level and application-module exported `Перем` variables referenced in a body.
#[derive(Default, Clone)]
pub(crate) struct SharedModuleVars {
    /// Canonical folded (`NormName::as_str`) names referenced in `body` for both current-module
    /// `Перем` and application-module exported `Перем` (invalidated by any mutating call or
    /// `Выполнить`).
    pub(crate) call_mutable: FxHashSet<Name>,
    /// Current-module `Перем` declarations referenced in `body` (also invalidated by self-object
    /// field writes).
    pub(crate) own_by_norm: FxHashSet<NormName>,
}

pub(super) type PreprocDecisionKey = (cfg_types::LocalRange, Option<cfg_types::LocalRange>);

pub(super) fn collect_local_bindings_stmts(
    body: &Body,
    stmts: &[StmtIdx],
    dead_stmts: &FxHashSet<StmtIdx>,
    decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
    out: &mut FxHashSet<NormName>,
) {
    for &stmt_idx in stmts {
        if dead_stmts.contains(&stmt_idx) {
            continue;
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::VarDecl { bindings } => {
                for &b in bindings.iter() {
                    out.insert(NormName::intern(body.binding_idx(b).name.as_str()));
                }
            }
            Stmt::For { var, body: inner, .. } | Stmt::ForEach { var, body: inner, .. } => {
                out.insert(NormName::intern(body.binding_idx(*var).name.as_str()));
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
            }
            Stmt::While { body: inner, .. } => {
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
            }
            Stmt::If(if_stmt) => {
                collect_local_bindings_stmts(
                    body,
                    &if_stmt.then_branch,
                    dead_stmts,
                    decisions,
                    out,
                );
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                }
            }
            Stmt::Try { body: inner, except } => {
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
                collect_local_bindings_stmts(body, except, dead_stmts, decisions, out);
            }
            Stmt::PreprocIf(pre) => {
                let Some(map) = decisions else {
                    continue;
                };
                let then_key = (pre.condition_range, Some(pre.directive_range));
                let then_val = map.get(&then_key).copied().flatten();
                if then_val == Some(true) {
                    collect_local_bindings_stmts(
                        body,
                        &pre.then_branch,
                        dead_stmts,
                        decisions,
                        out,
                    );
                    continue;
                }
                let mut all_prior_false = then_val == Some(false);
                let mut taken = false;
                for (cond_range, dir_range, branch) in pre.elsif_branches.iter() {
                    let key = (*cond_range, Some(*dir_range));
                    let val = map.get(&key).copied().flatten();
                    if all_prior_false && val == Some(true) {
                        collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                        taken = true;
                        break;
                    }
                    all_prior_false &= val == Some(false);
                }
                if !taken && all_prior_false {
                    if let Some(branch) = &pre.else_branch {
                        collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Local bindings (parameters, `Перем`, loop variables) that are guaranteed active in `body` under
/// `decisions` (or unconditionally across all compilation environments when `decisions` is `None`).
pub(crate) fn active_local_bindings_for_preproc(
    body: &Body,
    dead_stmts: &FxHashSet<StmtIdx>,
    decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
) -> FxHashSet<NormName> {
    let mut locals: FxHashSet<NormName> =
        body.params().map(|id| NormName::intern(body.binding(id).name.as_str())).collect();
    collect_local_bindings_stmts(body, body.body_stmts_typed(), dead_stmts, decisions, &mut locals);
    locals
}

/// Canonical folded (`NormName::as_str`) names of module-level `Перем` declarations and
/// application-module exported variables actually referenced in `body` and not unconditionally
/// shadowed by a parameter or a local binding outside `#Если` branches. Reads
/// `module_variable_names_query` and application-module interfaces so per-method Salsa queries
/// do not take a whole-file `item_tree` or `module_bodies` dependency.
pub(crate) fn module_variable_names(
    db: &dyn HirDatabase,
    file_id: FileId,
    paired_base: Option<hir_def::ModuleId>,
    body: &Body,
    dead_stmts: &FxHashSet<StmtIdx>,
) -> SharedModuleVars {
    let unconditional_locals = active_local_bindings_for_preproc(body, dead_stmts, None);
    let mut referenced: FxHashSet<NormName> = FxHashSet::default();
    for (_, expr) in body.exprs_iter() {
        if let Expr::Path(name) = expr {
            referenced.insert(NormName::intern(name.as_str()));
        }
    }
    if referenced.is_empty() {
        return SharedModuleVars::default();
    }
    let mut out = SharedModuleVars::default();
    let files = std::iter::once(file_id)
        .chain(paired_base.map(|base| base.file_id).filter(|&f| f != file_id));
    for f in files {
        let declared = hir_def::module_variable_names_query(db, base_db::FileIdInput::new(db, f));
        for var_name in declared.iter() {
            if !unconditional_locals.contains(var_name) && referenced.contains(var_name) {
                out.call_mutable.insert(Name::new(var_name.as_str()));
                out.own_by_norm.insert(*var_name);
            }
        }
    }
    let resolver = hir_def::resolver::Resolver::for_module(hir_def::ModuleId::new(file_id));
    let app_exports = resolver.application_module_exports(db);
    for entry in app_exports.entries {
        if entry.capabilities.readable_as_value == Some(true)
            && matches!(entry.definition, hir_def::resolver::GlobalExportDefinition::Variable(_))
        {
            let norm = NormName::intern(entry.name.as_str());
            if !unconditional_locals.contains(&norm) && referenced.contains(&norm) {
                out.call_mutable.insert(Name::new(norm.as_str()));
            }
        }
    }
    out
}

/// Target of a member write (`base.Field = ...` or `base["Field"] = ...`) that can overwrite
/// an export module-level `Перем` when `base` may alias the current module object.
pub(crate) enum SelfWriteTarget {
    Name(NormName),
    AnyDynamic,
}

pub(crate) fn classify_self_write_target(
    body: &Body,
    target: ExprIdx,
) -> Option<(ExprIdx, SelfWriteTarget)> {
    match body.expr_idx(target) {
        Expr::Field { base, field } => {
            Some((*base, SelfWriteTarget::Name(NormName::intern(field.as_str()))))
        }
        Expr::Index { base, index } => match body.expr_idx(*index) {
            Expr::Literal(hir_def::hir::Literal::String(key)) => {
                Some((*base, SelfWriteTarget::Name(NormName::intern(key.as_str()))))
            }
            Expr::Literal(_) => None,
            _ => Some((*base, SelfWriteTarget::AnyDynamic)),
        },
        _ => None,
    }
}

pub(crate) fn type_may_be_module_self(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::Unknown
        | TypeKind::Any
        | TypeKind::ThisObject { .. }
        | TypeKind::ThisManager { .. }
        | TypeKind::MetadataRef(_)
        | TypeKind::MetadataObject(_)
        | TypeKind::ObjectManager(_)
        | TypeKind::MetadataReference { .. } => true,
        TypeKind::PlatformObject(facet) => {
            crate::platform_type_name::is_module_backed_platform_object_name(&facet.name)
        }
        TypeKind::Union(arms) => arms.iter().any(|&arm| type_may_be_module_self(db, arm)),
        _ => false,
    }
}
