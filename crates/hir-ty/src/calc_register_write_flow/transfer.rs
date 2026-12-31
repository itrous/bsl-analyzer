use std::cell::RefCell;

use cfg::CfgEdgeType;
use dataflow::Transfer;
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, MethodKey, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::eq_ignore_case;

use super::state::{
    folded, is_declared, is_eval, is_one_of, is_own_write, is_records, is_this_object,
    join_sets_opt, pass_args_external, EvalOut, Facts, Observations, RecordFlowState, State, Value,
    WriteMode, ADD_RECORD, GET_RECORD, LOAD_COLUMN, NEUTRAL_PROPERTIES, READ_ONLY, WRITE,
};
use super::{ModuleAnalyzer, CALL_DEPTH_LIMIT};
use crate::query_text_dataflow::ExcEdges;
use crate::query_text_dataflow_state::{
    is_trivial_non_raising_stmt, transfer_flow_edge, FlowDomain, FlowState, Reach,
};

#[derive(Clone, Copy)]
pub(super) struct MethodFlowCtx<'a> {
    pub(super) analyzer: &'a ModuleAnalyzer<'a>,
    pub(super) method_key: MethodKey,
    pub(super) exc_edges: &'a ExcEdges,
    pub(super) for_each_vars: &'a FxHashSet<BindingId>,
    pub(super) for_each_collection_of: &'a FxHashMap<ExprId, BindingId>,
    pub(super) empty_for_vars: &'a FxHashSet<BindingId>,
    pub(super) nested_exc_sets: Option<&'a RefCell<Option<Vec<Facts>>>>,
}

pub(super) struct RecordFlowTransfer<'a> {
    pub(super) ctx: MethodFlowCtx<'a>,
}

pub(super) struct StepSink<'a> {
    pub(super) obs: Option<&'a mut Observations>,
    pub(super) exc_sets: Option<&'a mut Option<Vec<Facts>>>,
}

impl StepSink<'_> {
    fn reborrow(&mut self) -> StepSink<'_> {
        StepSink { obs: self.obs.as_deref_mut(), exc_sets: self.exc_sets.as_deref_mut() }
    }
}

impl Transfer<RecordFlowState> for RecordFlowTransfer<'_> {
    fn transfer_stmt(
        &self,
        stmt_id: RawIdx,
        state: &RecordFlowState,
        body: &Body,
    ) -> RecordFlowState {
        let mut next = state.clone();
        self.transfer_stmt_in_place(stmt_id, &mut next, body);
        next
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut RecordFlowState, body: &Body) {
        let Reach::Reached(normal) = &mut state.normal else {
            *state = RecordFlowState::unreached();
            return;
        };
        let stmt_id_typed = StmtId::from_raw(stmt_id);
        state.skipped = Reach::Unreached;
        state.const_branch = None;
        let track_exc = self.ctx.exc_edges.stmts.contains(&stmt_id_typed)
            && !is_trivial_non_raising_stmt(body, stmt_id_typed.to_idx());
        let collect_exc = track_exc || self.ctx.nested_exc_sets.is_some();
        let mut callee_exc_sets: Option<Vec<Facts>> = None;
        if track_exc {
            state.exceptional.join_in_place(&Reach::Reached(normal.clone()));
        }
        let mut sink =
            StepSink { obs: None, exc_sets: collect_exc.then_some(&mut callee_exc_sets) };
        self.ctx.step_stmt(stmt_id, normal, body, &mut sink);
        if let Some(sets) = callee_exc_sets {
            if track_exc {
                if let Reach::Reached(exc) = &mut state.exceptional {
                    exc.join_sets(&sets);
                }
            }
            if let Some(acc) = self.ctx.nested_exc_sets {
                join_sets_opt(&mut acc.borrow_mut(), &sets);
            }
        }
        if track_exc {
            state.exceptional.join_in_place(&Reach::Reached(normal.clone()));
        }
    }

    fn transfer_expr(
        &self,
        expr_id: ExprId,
        state: &RecordFlowState,
        body: &Body,
    ) -> RecordFlowState {
        let Reach::Reached(input) = &state.normal else {
            return RecordFlowState::unreached();
        };
        let mut normal = (**input).clone();
        let may_raise = self.ctx.exc_edges.exprs.contains(&expr_id)
            && !matches!(body.expr(expr_id), Expr::Literal(_));
        let collect_exc = may_raise || self.ctx.nested_exc_sets.is_some();
        let mut callee_exc_sets: Option<Vec<Facts>> = None;
        let mut sink =
            StepSink { obs: None, exc_sets: collect_exc.then_some(&mut callee_exc_sets) };
        let out = self.ctx.eval_expr(expr_id.to_idx(), &mut normal, body, &mut sink);
        if let Some(&loop_var) = self.ctx.for_each_collection_of.get(&expr_id) {
            match out.value {
                Some(val) => {
                    normal.loop_collections.insert(loop_var, val);
                }
                None => {
                    normal.loop_collections.remove(&loop_var);
                }
            }
        }
        let mut exceptional = state.exceptional.clone();
        let track_exc = may_raise && out.const_bool.is_none();
        if track_exc {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
            exceptional.join_in_place(&Reach::reached(normal.clone()));
        }
        if let Some(sets) = callee_exc_sets {
            if track_exc {
                if let Reach::Reached(exc) = &mut exceptional {
                    exc.join_sets(&sets);
                }
            }
            if let Some(acc) = self.ctx.nested_exc_sets {
                join_sets_opt(&mut acc.borrow_mut(), &sets);
            }
        }
        FlowState {
            normal: Reach::reached(normal),
            exceptional,
            skipped: Reach::Unreached,
            const_branch: out.const_bool,
        }
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &RecordFlowState) -> RecordFlowState {
        transfer_flow_edge(edge_kind, state)
    }

    fn transfer_loop_var_bind(
        &self,
        loop_var: BindingId,
        state: &mut RecordFlowState,
        body: &Body,
    ) {
        let Reach::Reached(input) = &state.normal else {
            *state = RecordFlowState::unreached();
            return;
        };
        let is_for_each = self.ctx.for_each_vars.contains(&loop_var);
        let is_empty_for = self.ctx.empty_for_vars.contains(&loop_var);
        let skipped = if is_for_each { Reach::Reached(input.clone()) } else { Reach::Unreached };
        let mut normal = (**input).clone();
        let name = folded(body.binding(loop_var).name.as_str());
        if is_for_each {
            let item = match normal.loop_collections.get(&loop_var).copied() {
                Some(Value::Set(set) | Value::MaybeSet(set)) => Some(Value::Record(set)),
                Some(Value::AllSets) => {
                    normal.unknown(Value::AllSets);
                    None
                }
                _ => None,
            };
            normal.set_name(name, item);
        } else {
            normal.set_name(name, None);
        }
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

impl MethodFlowCtx<'_> {
    pub(super) fn step_stmt(
        &self,
        stmt_raw: RawIdx,
        state: &mut State,
        body: &Body,
        sink: &mut StepSink<'_>,
    ) {
        match body.stmt(StmtId::from_raw(stmt_raw)) {
            Stmt::Expr(expr) => {
                let _ = self.eval_expr(*expr, state, body, sink);
            }
            Stmt::Assign { target, value } => {
                let rhs = self.eval_expr(*value, state, body, sink).value;
                self.store(body, *target, rhs, state, sink);
            }
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let name = folded(body.binding_idx(binding).name.as_str());
                    state.set_name(name, None);
                }
            }
            Stmt::Return { value } => {
                let ret = value.and_then(|expr| self.eval_expr(expr, state, body, sink).value);
                state.return_value = ret;
            }
            Stmt::Raise { value } => {
                if let Some(expr) = value {
                    let _ = self.eval_expr(*expr, state, body, sink);
                }
            }
            Stmt::Execute { expr } => {
                let _ = self.eval_expr(*expr, state, body, sink);
                state.unknown(Value::AllSets);
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                let _ = self.eval_expr(*event, state, body, sink);
                let _ = self.eval_expr(*handler, state, body, sink);
            }
            Stmt::If(_)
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
    }

    pub(super) fn eval_expr(
        &self,
        expr: ExprIdx,
        state: &mut State,
        body: &Body,
        sink: &mut StepSink<'_>,
    ) -> EvalOut {
        match body.expr_idx(expr) {
            Expr::Literal(Literal::Bool(b)) => EvalOut { value: None, const_bool: Some(*b) },
            Expr::Missing | Expr::Literal(_) => EvalOut::NONE,
            Expr::Path(name) => EvalOut::value(self.lookup_name(body, name, state)),
            Expr::Field { base, field } => {
                let Some(base_val) = self.eval_expr(*base, state, body, sink).value else {
                    return EvalOut::NONE;
                };
                EvalOut::value(self.member(base_val, field.as_str()))
            }
            Expr::Index { base, index } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                let _ = self.eval_expr(*index, state, body, sink);
                let Some(base_val) = base_val else {
                    return EvalOut::NONE;
                };
                let value = match (base_val, body.expr_idx(*index)) {
                    (Value::Set(set) | Value::MaybeSet(set), _) => Some(Value::Record(set)),
                    (base_val, Expr::Literal(Literal::String(name))) => self.member(base_val, name),
                    (Value::AllSets, _) => {
                        state.escaped(Value::AllSets);
                        None
                    }
                    (Value::ThisObject | Value::Record(_) | Value::Conflict, _) => None,
                };
                EvalOut::value(value)
            }
            Expr::Call { callee, args } => match body.expr_idx(*callee) {
                Expr::Path(name) => {
                    let arg_vals = self.eval_args(body, args, state, sink);
                    EvalOut::value(self.call_bare(name.as_str(), &arg_vals, state, sink))
                }
                Expr::Field { base, field } => EvalOut::value(self.method_call(
                    body,
                    expr,
                    *base,
                    field.as_str(),
                    args,
                    state,
                    sink,
                )),
                _ => {
                    let _ = self.eval_expr(*callee, state, body, sink);
                    let arg_vals = self.eval_args(body, args, state, sink);
                    pass_args_external(&arg_vals, state);
                    EvalOut::NONE
                }
            },
            Expr::MethodCall { receiver, method, args } => EvalOut::value(self.method_call(
                body,
                expr,
                *receiver,
                method.as_str(),
                args,
                state,
                sink,
            )),
            Expr::BinaryOp { lhs, rhs, op } => {
                let lhs_out = self.eval_expr(*lhs, state, body, sink);
                match op {
                    BinaryOp::And => match lhs_out.const_bool {
                        Some(false) => EvalOut { value: None, const_bool: Some(false) },
                        Some(true) => EvalOut {
                            value: None,
                            const_bool: self.eval_expr(*rhs, state, body, sink).const_bool,
                        },
                        None => {
                            let mut rhs_state = state.clone();
                            let _ = self.eval_expr(*rhs, &mut rhs_state, body, sink);
                            state.join_in_place(&rhs_state);
                            EvalOut::NONE
                        }
                    },
                    BinaryOp::Or => match lhs_out.const_bool {
                        Some(true) => EvalOut { value: None, const_bool: Some(true) },
                        Some(false) => EvalOut {
                            value: None,
                            const_bool: self.eval_expr(*rhs, state, body, sink).const_bool,
                        },
                        None => {
                            let mut rhs_state = state.clone();
                            let _ = self.eval_expr(*rhs, &mut rhs_state, body, sink);
                            state.join_in_place(&rhs_state);
                            EvalOut::NONE
                        }
                    },
                    _ => {
                        let _ = self.eval_expr(*rhs, state, body, sink);
                        EvalOut::NONE
                    }
                }
            }
            Expr::UnaryOp { expr: inner, op } => {
                let inner_out = self.eval_expr(*inner, state, body, sink);
                EvalOut {
                    value: None,
                    const_bool: (*op == UnaryOp::Not)
                        .then(|| inner_out.const_bool.map(|b| !b))
                        .flatten(),
                }
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                let cond = self.eval_expr(*condition, state, body, sink);
                match cond.const_bool {
                    Some(true) => self.eval_expr(*then_expr, state, body, sink),
                    Some(false) => self.eval_expr(*else_expr, state, body, sink),
                    None => {
                        let mut then_state = state.clone();
                        let then_out = self.eval_expr(*then_expr, &mut then_state, body, sink);
                        let mut else_state = state.clone();
                        let else_out = self.eval_expr(*else_expr, &mut else_state, body, sink);
                        then_state.join_in_place(&else_state);
                        let value = then_state.join_values(then_out.value, else_out.value);
                        *state = then_state;
                        EvalOut::value(value)
                    }
                }
            }
            Expr::New { args, .. } | Expr::Array(args) => {
                for (_, value) in self.eval_args(body, args, state, sink) {
                    if let Some(value) = value {
                        state.escaped(value);
                    }
                }
                EvalOut::NONE
            }
            Expr::Await { expr: inner } => self.eval_expr(*inner, state, body, sink),
        }
    }

    fn eval_args(
        &self,
        body: &Body,
        args: &[ExprIdx],
        state: &mut State,
        sink: &mut StepSink<'_>,
    ) -> Vec<(ExprIdx, Option<Value>)> {
        args.iter().map(|&arg| (arg, self.eval_expr(arg, state, body, sink).value)).collect()
    }

    fn lookup_name(&self, body: &Body, name: &hir_def::Name, state: &State) -> Option<Value> {
        if let Some(&value) = state.names.get(&folded(name.as_str())) {
            return Some(value);
        }
        let value = if is_records(name.as_str()) {
            Value::AllSets
        } else if is_this_object(name.as_str()) {
            Value::ThisObject
        } else {
            return None;
        };
        (!is_declared(body, name.as_str()) && !self.analyzer.is_module_variable(name))
            .then_some(value)
    }

    fn member(&self, base: Value, member: &str) -> Option<Value> {
        match base {
            Value::ThisObject if is_records(member) => Some(Value::AllSets),
            Value::AllSets => self
                .analyzer
                .registers
                .iter()
                .position(|register| eq_ignore_case(register.name(), member))
                .map(Value::Set),
            Value::ThisObject | Value::Set(_) | Value::MaybeSet(_) if is_this_object(member) => {
                Some(base)
            }
            _ => None,
        }
    }

    fn store(
        &self,
        body: &Body,
        target: ExprIdx,
        value: Option<Value>,
        state: &mut State,
        sink: &mut StepSink<'_>,
    ) {
        match body.expr_idx(target) {
            Expr::Path(_) => self.analyzer.store_path(body, target, value, state),
            Expr::Field { base, field } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                self.store_member(base_val, Some(field.as_str()), state);
                if let Some(value) = value {
                    state.escaped(value);
                }
            }
            Expr::Index { base, index } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                let _ = self.eval_expr(*index, state, body, sink);
                let field = match body.expr_idx(*index) {
                    Expr::Literal(Literal::String(name)) => Some(name.as_str()),
                    _ => None,
                };
                self.store_member(base_val, field, state);
                if let Some(value) = value {
                    state.escaped(value);
                }
            }
            _ => {
                let _ = self.eval_expr(target, state, body, sink);
                if let Some(value) = value {
                    state.escaped(value);
                }
            }
        }
    }

    fn store_member(&self, base: Option<Value>, member: Option<&str>, state: &mut State) {
        match (base, member) {
            (Some(Value::Record(set)), Some(field)) => self.field_assigned(set, field, state),
            (Some(Value::Set(_) | Value::MaybeSet(_)), Some(property))
                if is_one_of(property, NEUTRAL_PROPERTIES) => {}
            (
                Some(
                    value
                    @ (Value::Record(_) | Value::Set(_) | Value::MaybeSet(_) | Value::AllSets),
                ),
                _,
            ) => state.changed(value),
            (Some(Value::ThisObject | Value::Conflict) | None, _) => {}
        }
    }

    /// A resource and an attribute live in the main table only; a dimension, period, or
    /// calculation type decides the actual action period.
    fn field_assigned(&self, set: usize, field: &str, state: &mut State) {
        let register = &self.analyzer.registers[set];
        if register.resources().iter().any(|it| eq_ignore_case(it.name(), field)) {
            state.calculated(set);
        } else if !register
            .attributes()
            .iter()
            .any(|it| it.name_en().is_none() && eq_ignore_case(it.name(), field))
        {
            state.changed(Value::Record(set));
        }
    }

    fn call_bare(
        &self,
        name: &str,
        args: &[(ExprIdx, Option<Value>)],
        state: &mut State,
        sink: &mut StepSink<'_>,
    ) -> Option<Value> {
        let key = MethodKey::first(name);
        if self.analyzer.bodies.body(key).is_none() {
            pass_args_external(args, state);
            if is_own_write(name) || is_eval(name) {
                state.unknown(Value::AllSets);
            }
            return None;
        }
        if !self.analyzer.relevant.contains(&key) && args.iter().all(|(_, value)| value.is_none()) {
            return None;
        }
        let ambiguous = self.analyzer.bodies.body(MethodKey::nth(name, 1)).is_some();
        let in_stack = {
            let stack = self.analyzer.stack.borrow();
            stack.contains(&key) || stack.len() >= CALL_DEPTH_LIMIT
        };
        if ambiguous || in_stack {
            pass_args_external(args, state);
            state.unknown(Value::AllSets);
            return None;
        }
        let mut sub_sink = sink.reborrow();
        self.analyzer.run_method(key, state, args, &mut sub_sink)
    }

    #[allow(clippy::too_many_arguments)]
    fn method_call(
        &self,
        body: &Body,
        call: ExprIdx,
        receiver: ExprIdx,
        method: &str,
        args: &[ExprIdx],
        state: &mut State,
        sink: &mut StepSink<'_>,
    ) -> Option<Value> {
        let receiver_value = self.eval_expr(receiver, state, body, sink).value;
        let values = self.eval_args(body, args, state, sink);
        if is_one_of(method, WRITE) {
            match receiver_value {
                Some(Value::ThisObject) => return self.call_bare(method, &values, state, sink),
                Some(value @ (Value::Set(set) | Value::MaybeSet(set))) => {
                    self.handle_write(
                        call,
                        value,
                        set,
                        WriteMode::of(body, args),
                        state,
                        sink.obs.as_deref_mut(),
                    );
                    return None;
                }
                Some(Value::AllSets) => {
                    pass_args_external(&values, state);
                    state.unknown(Value::AllSets);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, call, None, false);
                    }
                    return None;
                }
                Some(record @ Value::Record(_)) => {
                    pass_args_external(&values, state);
                    state.changed(record);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, call, None, false);
                    }
                    return None;
                }
                Some(Value::Conflict) | None => {
                    if let Some(set) = self.set_behind(body, receiver, state) {
                        state.unknown(set);
                    }
                    pass_args_external(&values, state);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, call, None, false);
                    }
                    return None;
                }
            }
        }

        match receiver_value {
            Some(Value::ThisObject) => return self.call_bare(method, &values, state, sink),
            Some(value @ (Value::Set(set) | Value::MaybeSet(set))) => {
                if is_one_of(method, READ_ONLY) {
                    return None;
                }
                if is_one_of(method, GET_RECORD) {
                    return Some(Value::Record(set));
                }
                if is_one_of(method, LOAD_COLUMN) {
                    match args.get(1).map(|&field| body.expr_idx(field)) {
                        Some(Expr::Literal(Literal::String(field))) => {
                            self.field_assigned(set, field, state)
                        }
                        _ => state.changed(value),
                    }
                    return None;
                }
                pass_args_external(&values, state);
                state.changed(value);
                return is_one_of(method, ADD_RECORD).then_some(Value::Record(set));
            }
            Some(Value::AllSets) => {
                pass_args_external(&values, state);
                state.unknown(Value::AllSets);
                state.escaped(Value::AllSets);
            }
            Some(record @ Value::Record(_)) => {
                pass_args_external(&values, state);
                state.changed(record);
            }
            Some(Value::Conflict) | None => {
                if let Some(set) = self.set_behind(body, receiver, state) {
                    state.unknown(set);
                }
                pass_args_external(&values, state);
            }
        }
        None
    }

    fn handle_write(
        &self,
        call: ExprIdx,
        value: Value,
        register: usize,
        mode: WriteMode,
        state: &mut State,
        obs: Option<&mut Observations>,
    ) {
        match (mode, value) {
            (WriteMode::MainTable, _) => {
                state.written_main_table(register);
                if let Some(obs) = obs {
                    obs.record(self.method_key, call, None, false);
                }
            }
            (WriteMode::Full { recommend_write_only }, Value::Set(_)) => {
                let repeats = recommend_write_only && state.repeats_the_period(register);
                state.written_in_full(register);
                if let Some(obs) = obs {
                    obs.record(
                        self.method_key,
                        call,
                        recommend_write_only.then_some(register),
                        repeats,
                    );
                }
            }
            (WriteMode::Full { .. }, _) | (WriteMode::Unknown, _) => {
                state.unknown(value);
                if let Some(obs) = obs {
                    obs.record(self.method_key, call, None, false);
                }
            }
        }
    }

    /// The record set that the expression is a part of, such as its `Отбор`.
    fn set_behind(&self, body: &Body, expr: ExprIdx, state: &State) -> Option<Value> {
        let Expr::Field { base, .. } = body.expr_idx(expr) else { return None };
        match self.place(body, *base, state) {
            Some(set @ (Value::Set(_) | Value::MaybeSet(_))) => Some(set),
            _ => self.set_behind(body, *base, state),
        }
    }

    fn place(&self, body: &Body, expr: ExprIdx, state: &State) -> Option<Value> {
        match body.expr_idx(expr) {
            Expr::Path(name) => self.lookup_name(body, name, state),
            Expr::Field { base, field } => {
                self.member(self.place(body, *base, state)?, field.as_str())
            }
            _ => None,
        }
    }
}
