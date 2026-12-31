//! Forward CFG dataflow tracking parameter bindings of local unshared `Запрос` / `Query`
//! objects up to each reachable `Выполнить()` / `ВыполнитьПакет()` call.
//!
//! For each query string literal executed on a tracked local `Запрос`, computes the set of
//! parameter names that may have been set before every reachable tracked execution of that
//! literal. A parameter missing from that set is certainly unset at some reachable execution.

use std::sync::Arc;

use cfg::{CfgEdgeType, CfgVertex};
use dataflow::{DataflowSolver, Direction, Transfer};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::fold_lower_per_char;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::InferOwnerResult;
use crate::query_text_dataflow::{collect_exc_edges, ExcEdges};
use crate::query_text_dataflow_state::{
    const_bool_expr, is_trivial_non_raising_stmt, query_constructor_args, transfer_flow_edge,
    transfer_flow_preproc_edge, FlowDomain, FlowState, Reach,
};
use crate::query_text_executed::{as_method_call, is_any_of};

const QUERY_PARAM_FLOW_WORK_BUDGET: usize = 500_000;

/// Parameter coverage facts for a query string literal executed on an unshared local `Запрос`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutedQueryParameterFacts {
    /// Folded lowercase parameter names that may have been set before every reachable tracked
    /// execution of this literal. A query parameter absent from this set is certainly unset at
    /// some reachable execution.
    pub covered_params: FxHashSet<String>,
}

impl ExecutedQueryParameterFacts {
    pub fn is_parameter_covered(&self, name: &str) -> bool {
        self.covered_params.contains(&fold_lower_per_char(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextState {
    Unset,
    Literal(ExprId),
    Dynamic,
}

impl TextState {
    fn join_in_place(&mut self, other: Self) {
        match (*self, other) {
            (a, b) if a == b => {}
            (Self::Unset, b) => *self = b,
            (_, Self::Unset) => {}
            _ => *self = Self::Dynamic,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedQuery {
    text: TextState,
    /// Parameters that may have been set before the first execution of the current query text.
    params_before_exec: FxHashSet<String>,
    /// All parameters that may have been set on this `Запрос` object so far.
    all_params: FxHashSet<String>,
    /// Whether some path reaches this point without having executed the current query text yet.
    has_unexecuted_path: bool,
}

impl TrackedQuery {
    fn new(text: TextState) -> Self {
        Self {
            text,
            params_before_exec: FxHashSet::default(),
            all_params: FxHashSet::default(),
            has_unexecuted_path: true,
        }
    }

    fn join_in_place(&mut self, other: &Self) {
        self.text.join_in_place(other.text);
        self.params_before_exec.extend(other.params_before_exec.iter().cloned());
        self.all_params.extend(other.all_params.iter().cloned());
        self.has_unexecuted_path |= other.has_unexecuted_path;
    }

    fn work_weight(&self) -> usize {
        1usize.saturating_add(self.params_before_exec.len()).saturating_add(self.all_params.len())
    }
}

/// Maps local variable names (folded lowercase) to their tracked unshared `Запрос` state.
/// Variables absent from `vars` are `Unknown` (top).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VarState {
    vars: FxHashMap<String, TrackedQuery>,
}

impl FlowDomain for VarState {
    fn join_in_place(&mut self, other: &Self) {
        self.vars.retain(|name, state| {
            let Some(other_state) = other.vars.get(name) else {
                return false;
            };
            state.join_in_place(other_state);
            true
        });
    }

    fn work_weight(&self) -> usize {
        self.vars.values().fold(0usize, |acc, q| acc.saturating_add(q.work_weight())).max(1)
    }
}

type ParamFlowState = FlowState<VarState>;

#[derive(Default)]
struct Observations {
    covered_by_literal: FxHashMap<ExprId, FxHashSet<String>>,
}

impl Observations {
    fn record_execution(&mut self, literal: ExprId, params_before_exec: &FxHashSet<String>) {
        self.covered_by_literal
            .entry(literal)
            .and_modify(|existing| existing.retain(|p| params_before_exec.contains(p)))
            .or_insert_with(|| params_before_exec.clone());
    }
}

/// Computes [`ExecutedQueryParameterFacts`] for every query literal executed as the text of a
/// local unshared `Запрос` in `flow`.
///
/// Conservatively returns an empty map when the owner never compiles in any environment, when
/// the body has incomplete lowering, torn conditionals, an unspliced `#Вставка` extension
/// directive, an unresolved `Перейти` jump, or when the CFG solver exceeds its work budget.
pub fn executed_query_parameter_facts(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    is_method: bool,
) -> FxHashMap<ExprId, ExecutedQueryParameterFacts> {
    let body = flow.body();
    if infer.owner_is_dead()
        || body.sdbl_exprs().next().is_none()
        || body.is_lowering_incomplete()
        || body.has_torn_conditionals()
        || body.has_extension_insert()
        || hir_def::body::events::has_unresolved_jump(body)
    {
        return FxHashMap::default();
    }

    let has_query_ctor = body
        .exprs_iter()
        .any(|(id, _)| query_constructor_args(db, infer, body, id.to_idx()).is_some());
    if !has_query_ctor {
        return FxHashMap::default();
    }

    let mut for_each_vars: FxHashSet<BindingId> = FxHashSet::default();
    let mut empty_for_vars: FxHashSet<BindingId> = FxHashSet::default();
    for (_, stmt) in body.stmts_iter() {
        match stmt {
            Stmt::ForEach { var, .. } => {
                for_each_vars.insert(BindingId::from_idx(*var));
            }
            Stmt::For { var, from, to, .. } => {
                if let (
                    Expr::Literal(Literal::Number(start)),
                    Expr::Literal(Literal::Number(end)),
                ) = (body.expr_idx(*from), body.expr_idx(*to))
                {
                    if start > end {
                        empty_for_vars.insert(BindingId::from_idx(*var));
                    }
                }
            }
            _ => {}
        }
    }

    let mut param_names: FxHashSet<String> = FxHashSet::default();
    if is_method {
        for param in body.params() {
            param_names.insert(fold_lower_per_char(body.binding(param).name.as_str()));
        }
    }

    let compilations = infer.text_flow().compilations(body, infer.owner(), infer.implicit_locals());
    if compilations.is_empty() {
        return FxHashMap::default();
    }
    let local_writes = &infer.text_flow().local_writes;

    let cfg = flow.cfg(db);
    let mut remaining_work = QUERY_PARAM_FLOW_WORK_BUDGET;
    let mut observations = Observations::default();

    for compilation in &compilations {
        let label_flow =
            crate::value_origin::compiled_labels(body, infer.owner(), &compilation.excluded);
        let active_cfg = match &label_flow {
            Some(lf) => lf.cfg(db),
            None => Arc::clone(&cfg),
        };
        let active_body = label_flow.as_ref().map_or(body, BodyFlow::body);

        let exc_edges = collect_exc_edges(&active_cfg);

        let ctx = ParamFlowCtx {
            db,
            infer,
            for_each_vars: &for_each_vars,
            empty_for_vars: &empty_for_vars,
            param_names: &param_names,
            local_writes,
            declared_writes: &compilation.declared_writes,
            exc_edges: &exc_edges,
            preproc_choices: &compilation.choices,
            excluded_stmts: &compilation.excluded,
        };

        let mut spend = |units: usize| {
            if units > remaining_work {
                remaining_work = 0;
                false
            } else {
                remaining_work -= units;
                true
            }
        };

        let max_iterations = active_cfg.vertex_count().saturating_mul(16).max(4096);
        let mut solver = DataflowSolver::new(
            Arc::clone(&active_cfg),
            (**active_body).clone(),
            ParamFlowTransfer { ctx },
        );
        solver.set_direction(Direction::Forward);
        solver.set_max_iterations(max_iterations);
        if !solver.set_bottom_factory_with_work(ParamFlowState::unreached, 1, &mut spend) {
            return FxHashMap::default();
        }
        solver.set_initial_state(ParamFlowState::entering(Reach::reached(VarState::default())));

        let Some(result) = solver.solve_with_work(&mut spend) else {
            return FxHashMap::default();
        };
        if !result.converged() {
            return FxHashMap::default();
        }

        for block_idx in active_cfg.reverse_postorder() {
            let Some(FlowState { normal: Reach::Reached(entry_state), .. }) =
                result.block_in(block_idx)
            else {
                continue;
            };
            let Some(vertex) = active_cfg.vertex(block_idx) else {
                continue;
            };
            let mut state = (**entry_state).clone();
            match vertex {
                CfgVertex::BasicBlock(block) => {
                    for &stmt_id in block.statements() {
                        if !compilation.excluded.contains(&stmt_id) {
                            ctx.step_stmt(
                                stmt_id.into_raw(),
                                &mut state,
                                active_body,
                                None,
                                Some(&mut observations),
                            );
                        }
                    }
                }
                CfgVertex::Conditional(cond) => {
                    ctx.eval_expr(
                        cond.condition.to_idx(),
                        &mut state,
                        active_body,
                        Some(&mut observations),
                    );
                }
                CfgVertex::WhileHeader(header) => {
                    ctx.eval_expr(
                        header.condition.to_idx(),
                        &mut state,
                        active_body,
                        Some(&mut observations),
                    );
                }
                CfgVertex::LoopEntry(entry) => {
                    for &root in entry.roots() {
                        ctx.eval_expr(
                            root.to_idx(),
                            &mut state,
                            active_body,
                            Some(&mut observations),
                        );
                    }
                }
                CfgVertex::Exit
                | CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_)
                | CfgVertex::Try
                | CfgVertex::PreprocCondition(_) => {}
            }
        }
    }

    observations
        .covered_by_literal
        .into_iter()
        .map(|(literal, covered_params)| (literal, ExecutedQueryParameterFacts { covered_params }))
        .collect()
}

#[derive(Clone, Copy)]
struct ParamFlowCtx<'a> {
    db: &'a dyn HirDatabase,
    infer: &'a InferOwnerResult,
    for_each_vars: &'a FxHashSet<BindingId>,
    empty_for_vars: &'a FxHashSet<BindingId>,
    param_names: &'a FxHashSet<String>,
    local_writes: &'a FxHashSet<ExprId>,
    declared_writes: &'a FxHashSet<ExprId>,
    exc_edges: &'a ExcEdges,
    preproc_choices: &'a FxHashMap<hir_def::LocalRange, bool>,
    excluded_stmts: &'a FxHashSet<StmtId>,
}

struct ParamFlowTransfer<'a> {
    ctx: ParamFlowCtx<'a>,
}

impl Transfer<ParamFlowState> for ParamFlowTransfer<'_> {
    fn transfer_stmt(
        &self,
        stmt_id: RawIdx,
        state: &ParamFlowState,
        body: &Body,
    ) -> ParamFlowState {
        let mut next = state.clone();
        self.transfer_stmt_in_place(stmt_id, &mut next, body);
        next
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut ParamFlowState, body: &Body) {
        let Reach::Reached(normal) = &mut state.normal else {
            *state = ParamFlowState::unreached();
            return;
        };
        let stmt_id_typed = StmtId::from_raw(stmt_id);
        state.skipped = Reach::Unreached;
        state.const_branch = None;
        if self.ctx.excluded_stmts.contains(&stmt_id_typed) {
            return;
        }
        let track_exc = self.ctx.exc_edges.stmts.contains(&stmt_id_typed)
            && !is_trivial_non_raising_stmt(body, stmt_id_typed.to_idx());
        if track_exc {
            state.exceptional.join_in_place(&Reach::Reached(normal.clone()));
            self.ctx.step_stmt(stmt_id, normal, body, Some(&mut state.exceptional), None);
        } else {
            self.ctx.step_stmt(stmt_id, normal, body, None, None);
        }
    }

    fn transfer_expr(
        &self,
        expr_id: ExprId,
        state: &ParamFlowState,
        body: &Body,
    ) -> ParamFlowState {
        let Reach::Reached(input) = &state.normal else {
            return ParamFlowState::unreached();
        };
        let const_branch = const_bool_expr(body, expr_id.to_idx());
        let mut exceptional = state.exceptional.clone();
        let track_exc = self.ctx.exc_edges.exprs.contains(&expr_id)
            && const_branch.is_none()
            && !matches!(body.expr(expr_id), Expr::Literal(_));
        if track_exc {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        let mut normal = (**input).clone();
        self.ctx.eval_expr(expr_id.to_idx(), &mut normal, body, None);
        if track_exc {
            exceptional.join_in_place(&Reach::reached(normal.clone()));
        }
        FlowState {
            normal: Reach::reached(normal),
            exceptional,
            skipped: Reach::Unreached,
            const_branch,
        }
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &ParamFlowState) -> ParamFlowState {
        transfer_flow_edge(edge_kind, state)
    }

    fn transfer_preproc_edge(
        &self,
        condition: hir_def::LocalRange,
        taken: bool,
        state: &mut ParamFlowState,
    ) {
        transfer_flow_preproc_edge(self.ctx.preproc_choices, condition, taken, state);
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut ParamFlowState, body: &Body) {
        let Reach::Reached(input) = &state.normal else {
            *state = ParamFlowState::unreached();
            return;
        };
        let is_empty_for = self.ctx.empty_for_vars.contains(&loop_var);
        let skipped = if self.ctx.for_each_vars.contains(&loop_var) {
            Reach::Reached(input.clone())
        } else {
            Reach::Unreached
        };
        let mut normal = (**input).clone();
        let name = fold_lower_per_char(body.binding(loop_var).name.as_str());
        normal.vars.remove(&name);
        let mut exceptional = state.exceptional.clone();
        if self.ctx.exc_edges.loop_vars.contains(&loop_var) {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        *state = FlowState {
            normal: Reach::reached(normal),
            exceptional,
            skipped,
            const_branch: is_empty_for.then_some(false),
        };
    }

    fn follows_possible_failures(&self) -> bool {
        true
    }
}

impl ParamFlowCtx<'_> {
    fn step_stmt(
        &self,
        stmt_raw: RawIdx,
        state: &mut VarState,
        body: &Body,
        exceptional: Option<&mut Reach<VarState>>,
        mut obs: Option<&mut Observations>,
    ) {
        let stmt = body.stmt(StmtId::from_raw(stmt_raw));
        match stmt {
            Stmt::Assign { target, value } => match body.expr_idx(*target) {
                Expr::Path(name) => {
                    let dst = fold_lower_per_char(name.as_str());
                    let target_id = ExprId::from_idx(*target);
                    let is_private_local = (self.local_writes.contains(&target_id)
                        || self.declared_writes.contains(&target_id))
                        && !self.param_names.contains(&dst);
                    if let Some((text_arg, other_args)) =
                        query_constructor_args(self.db, self.infer, body, *value)
                    {
                        if let Some(arg) = text_arg {
                            self.eval_expr(arg, state, body, obs.as_deref_mut());
                        }
                        for arg in other_args {
                            self.eval_expr(arg, state, body, obs.as_deref_mut());
                        }
                        state.vars.remove(&dst);
                        if is_private_local {
                            let text = match text_arg {
                                None => TextState::Unset,
                                Some(arg) if matches!(body.expr_idx(arg), Expr::Missing) => {
                                    TextState::Unset
                                }
                                Some(arg)
                                    if matches!(
                                        body.expr_idx(arg),
                                        Expr::Literal(Literal::String(_))
                                    ) =>
                                {
                                    TextState::Literal(ExprId::from_idx(arg))
                                }
                                Some(_) => TextState::Dynamic,
                            };
                            state.vars.insert(dst, TrackedQuery::new(text));
                        }
                    } else {
                        self.eval_expr(*value, state, body, obs.as_deref_mut());
                        state.vars.remove(&dst);
                    }
                }
                Expr::Field { base, field }
                    if matches!(body.expr_idx(*base), Expr::Path(_))
                        && is_any_of(field, &["Текст", "Text"]) =>
                {
                    self.eval_expr(*value, state, body, obs.as_deref_mut());
                    if let Expr::Path(name) = body.expr_idx(*base) {
                        let var = fold_lower_per_char(name.as_str());
                        if let Some(obj) = state.vars.get_mut(&var) {
                            if matches!(body.expr_idx(*value), Expr::Literal(Literal::String(_))) {
                                let lit = ExprId::from_idx(*value);
                                if matches!(obj.text, TextState::Literal(prev) if prev != lit)
                                    || matches!(obj.text, TextState::Dynamic)
                                {
                                    obj.params_before_exec = obj.all_params.clone();
                                }
                                obj.text = TextState::Literal(lit);
                            } else {
                                obj.text = TextState::Dynamic;
                            }
                            obj.has_unexecuted_path = true;
                        }
                    }
                }
                Expr::Field { base, field }
                    if matches!(body.expr_idx(*base), Expr::Path(_))
                        && is_any_of(field, &["МенеджерВременныхТаблиц", "TempTablesManager"]) =>
                {
                    self.eval_expr(*value, state, body, obs.as_deref_mut());
                }
                _ => {
                    self.eval_expr(*value, state, body, obs.as_deref_mut());
                    self.eval_expr(*target, state, body, obs.as_deref_mut());
                }
            },
            Stmt::Expr(expr) => {
                self.eval_expr(*expr, state, body, obs.as_deref_mut());
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    self.eval_expr(*expr, state, body, obs.as_deref_mut());
                }
            }
            Stmt::Execute { expr } => {
                self.eval_expr(*expr, state, body, obs.as_deref_mut());
                state.vars.clear();
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.eval_expr(*event, state, body, obs.as_deref_mut());
                self.eval_expr(*handler, state, body, obs);
            }
            Stmt::VarDecl { .. }
            | Stmt::If(_)
            | Stmt::PreprocIf(_)
            | Stmt::While { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::Try { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
        if let Some(exc) = exceptional {
            exc.join_in_place(&Reach::reached(state.clone()));
        }
    }

    fn eval_expr(
        &self,
        expr_idx: ExprIdx,
        state: &mut VarState,
        body: &Body,
        mut obs: Option<&mut Observations>,
    ) -> Option<bool> {
        let expr = body.expr_idx(expr_idx);
        if let Some((receiver, method, args)) = as_method_call(body, expr) {
            if is_any_of(method, &["УстановитьПараметр", "SetParameter"]) {
                if !matches!(body.expr_idx(receiver), Expr::Path(_)) {
                    self.eval_expr(receiver, state, body, obs.as_deref_mut());
                }
                for &arg in args {
                    self.eval_expr(arg, state, body, obs.as_deref_mut());
                }
                if let Expr::Path(name) = body.expr_idx(receiver) {
                    let var = fold_lower_per_char(name.as_str());
                    if state.vars.contains_key(&var) {
                        match args.first().map(|&arg| body.expr_idx(arg)) {
                            Some(Expr::Literal(Literal::String(param))) => {
                                let param_key = fold_lower_per_char(param.trim());
                                if let Some(obj) = state.vars.get_mut(&var) {
                                    obj.all_params.insert(param_key.clone());
                                    if obj.has_unexecuted_path {
                                        obj.params_before_exec.insert(param_key);
                                    }
                                }
                            }
                            _ => {
                                state.vars.remove(&var);
                            }
                        }
                    }
                }
                return None;
            }
            if is_any_of(method, &["Выполнить", "Execute", "ВыполнитьПакет", "ExecuteBatch"])
            {
                if !matches!(body.expr_idx(receiver), Expr::Path(_)) {
                    self.eval_expr(receiver, state, body, obs.as_deref_mut());
                }
                for &arg in args {
                    self.eval_expr(arg, state, body, obs.as_deref_mut());
                }
                if let Expr::Path(name) = body.expr_idx(receiver) {
                    let var = fold_lower_per_char(name.as_str());
                    if let Some(obj) = state.vars.get_mut(&var) {
                        if let Some(obs) = obs.as_deref_mut() {
                            if let TextState::Literal(lit) = obj.text {
                                obs.record_execution(lit, &obj.params_before_exec);
                            }
                        }
                        obj.has_unexecuted_path = false;
                    }
                }
                return None;
            }
            self.eval_expr(receiver, state, body, obs.as_deref_mut());
            for &arg in args {
                self.eval_expr(arg, state, body, obs.as_deref_mut());
            }
            return None;
        }

        match expr {
            Expr::Literal(Literal::Bool(b)) => Some(*b),
            Expr::Missing | Expr::Literal(_) => None,
            Expr::Path(name) => {
                // Any unhandled reference (alias, call argument, return, property access) escapes.
                state.vars.remove(&fold_lower_per_char(name.as_str()));
                None
            }
            Expr::Field { base, field } => {
                if matches!(body.expr_idx(*base), Expr::Path(_))
                    && is_any_of(
                        field,
                        &["Текст", "Text", "МенеджерВременныхТаблиц", "TempTablesManager"],
                    )
                {
                    return None;
                }
                self.eval_expr(*base, state, body, obs);
                None
            }
            Expr::BinaryOp { lhs, rhs, op } => {
                let lhs_val = self.eval_expr(*lhs, state, body, obs.as_deref_mut());
                match op {
                    BinaryOp::And => match lhs_val {
                        Some(false) => Some(false),
                        Some(true) => self.eval_expr(*rhs, state, body, obs),
                        None => {
                            let mut rhs_state = state.clone();
                            self.eval_expr(*rhs, &mut rhs_state, body, obs);
                            state.join_in_place(&rhs_state);
                            None
                        }
                    },
                    BinaryOp::Or => match lhs_val {
                        Some(true) => Some(true),
                        Some(false) => self.eval_expr(*rhs, state, body, obs),
                        None => {
                            let mut rhs_state = state.clone();
                            self.eval_expr(*rhs, &mut rhs_state, body, obs);
                            state.join_in_place(&rhs_state);
                            None
                        }
                    },
                    _ => {
                        self.eval_expr(*rhs, state, body, obs);
                        None
                    }
                }
            }
            Expr::UnaryOp { expr: inner, op } => {
                let inner_val = self.eval_expr(*inner, state, body, obs);
                if *op == UnaryOp::Not {
                    inner_val.map(|b| !b)
                } else {
                    None
                }
            }
            Expr::Await { expr: inner } => {
                self.eval_expr(*inner, state, body, obs);
                None
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                match self.eval_expr(*condition, state, body, obs.as_deref_mut()) {
                    Some(true) => self.eval_expr(*then_expr, state, body, obs),
                    Some(false) => self.eval_expr(*else_expr, state, body, obs),
                    None => {
                        let mut then_state = state.clone();
                        self.eval_expr(*then_expr, &mut then_state, body, obs.as_deref_mut());
                        let mut else_state = state.clone();
                        self.eval_expr(*else_expr, &mut else_state, body, obs);
                        then_state.join_in_place(&else_state);
                        *state = then_state;
                        None
                    }
                }
            }
            Expr::Call { callee, args } => {
                let is_eval = matches!(
                    body.expr_idx(*callee),
                    Expr::Path(name) if is_any_of(name, &["Вычислить", "Eval"])
                );
                if !matches!(body.expr_idx(*callee), Expr::Path(_)) {
                    self.eval_expr(*callee, state, body, obs.as_deref_mut());
                }
                for &arg in args {
                    self.eval_expr(arg, state, body, obs.as_deref_mut());
                }
                if is_eval {
                    state.vars.clear();
                }
                None
            }
            Expr::MethodCall { receiver, args, .. } => {
                // Handled by `as_method_call` above; keep exhaustive fallback.
                self.eval_expr(*receiver, state, body, obs.as_deref_mut());
                for &arg in args {
                    self.eval_expr(arg, state, body, obs.as_deref_mut());
                }
                None
            }
            Expr::Index { base, index } => {
                self.eval_expr(*base, state, body, obs.as_deref_mut());
                self.eval_expr(*index, state, body, obs);
                None
            }
            Expr::New { args, .. } | Expr::Array(args) => {
                for &arg in args {
                    self.eval_expr(arg, state, body, obs.as_deref_mut());
                }
                None
            }
        }
    }
}
