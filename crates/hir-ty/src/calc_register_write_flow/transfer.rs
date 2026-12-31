use std::cell::RefCell;

use cfg::CfgEdgeType;
use dataflow::Transfer;
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, LocalRange, MethodKey, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::eq_ignore_case;

use super::state::{
    folded, is_eval, is_one_of, is_own_write, is_records, is_this_object, pass_args_external,
    EvalOut, ExcSummary, Observations, RecordFlowState, State, Value, WriteMode, ADD_RECORD,
    GET_RECORD, LOAD_COLUMN, NEUTRAL_PROPERTIES, READ_ONLY, WRITE,
};
use super::{ModuleAnalyzer, CALL_DEPTH_LIMIT};
use crate::query_text_dataflow::ExcEdges;
use crate::query_text_dataflow_state::{
    is_trivial_non_raising_stmt, transfer_flow_edge, transfer_flow_preproc_edge, FlowDomain,
    FlowState, Reach,
};

#[derive(Clone, Copy)]
pub(super) struct MethodFlowCtx<'a> {
    pub(super) analyzer: &'a ModuleAnalyzer<'a>,
    pub(super) method_key: MethodKey,
    pub(super) exc_edges: &'a ExcEdges,
    pub(super) for_each_vars: &'a FxHashSet<BindingId>,
    pub(super) for_each_collection_of: &'a FxHashMap<ExprId, BindingId>,
    pub(super) empty_for_vars: &'a FxHashSet<BindingId>,
    pub(super) preproc_choices: &'a FxHashMap<LocalRange, bool>,
    /// Folded names of the current method's non-`Знач` parameters for exception-path writeback.
    pub(super) by_ref_param_names: &'a [String],
    /// Present when this method is analyzed as a callee under an enclosing `Попытка` in a caller;
    /// collects safety-weakening facts and by-ref parameter bindings at every possibly-raising point.
    pub(super) callee_exc: Option<&'a RefCell<ExcSummary>>,
}

pub(super) struct RecordFlowTransfer<'a> {
    pub(super) ctx: MethodFlowCtx<'a>,
}

pub(super) struct StepSink<'a> {
    pub(super) obs: Option<&'a mut Observations>,
    pub(super) exc: Option<&'a mut ExcSummary>,
    /// Set to `true` when an evaluated call never returns normally (e.g. always raises).
    pub(super) aborted: bool,
}

impl StepSink<'_> {
    fn reborrow(&mut self) -> StepSink<'_> {
        StepSink { obs: self.obs.as_deref_mut(), exc: self.exc.as_deref_mut(), aborted: false }
    }
}

struct MethodCallSite<'a> {
    call: ExprIdx,
    receiver: ExprIdx,
    method: &'a str,
    args: &'a [ExprIdx],
}

impl MethodFlowCtx<'_> {
    fn record_callee_exc_snapshot(&self, state: &State) {
        let Some(cell) = self.callee_exc else {
            return;
        };
        let mut acc = cell.borrow_mut();
        acc.join_safety_sets(&state.sets);
        let set_count = state.sets.len();
        for name in self.by_ref_param_names {
            let val = state.names.get(name).copied();
            acc.join_name(name.clone(), val, set_count);
        }
    }

    fn record_callee_exc_from_step(&self, step_exc: &ExcSummary, set_count: usize) {
        let Some(cell) = self.callee_exc else {
            return;
        };
        let mut acc = cell.borrow_mut();
        if let Some(sets) = &step_exc.sets {
            acc.join_safety_sets(sets);
        }
        for name in self.by_ref_param_names {
            if let Some(&val) = step_exc.names.get(name) {
                acc.join_name(name.clone(), val, set_count);
            }
        }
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
            state.skipped = Reach::Unreached;
            state.const_branch = None;
            return;
        };
        let stmt_id_typed = StmtId::from_raw(stmt_id);
        state.skipped = Reach::Unreached;
        state.const_branch = None;
        let may_raise = !is_trivial_non_raising_stmt(body, stmt_id_typed.to_idx());
        let track_exc = may_raise && self.ctx.exc_edges.stmts.contains(&stmt_id_typed);
        let collect_exc = track_exc || (may_raise && self.ctx.callee_exc.is_some());
        if track_exc {
            state.exceptional.join_in_place(&Reach::Reached(normal.clone()));
        }
        if may_raise {
            self.ctx.record_callee_exc_snapshot(normal);
        }
        let mut step_exc = ExcSummary::default();
        let aborted = {
            let mut sink =
                StepSink { obs: None, exc: collect_exc.then_some(&mut step_exc), aborted: false };
            self.ctx.step_stmt(stmt_id, normal, body, &mut sink);
            sink.aborted
        };
        let set_count = normal.sets.len();
        if collect_exc {
            if track_exc {
                if let Reach::Reached(exc) = &mut state.exceptional {
                    exc.join_exc_summary(&step_exc);
                    if !aborted {
                        exc.join_safety_sets(&normal.sets);
                        exc.join_names_from(&normal.names);
                    }
                }
            }
            self.ctx.record_callee_exc_from_step(&step_exc, set_count);
            if !aborted {
                self.ctx.record_callee_exc_snapshot(normal);
            }
        }
        if aborted {
            state.normal = Reach::Unreached;
        }
    }

    fn transfer_expr(
        &self,
        expr_id: ExprId,
        state: &RecordFlowState,
        body: &Body,
    ) -> RecordFlowState {
        let Reach::Reached(input) = &state.normal else {
            return FlowState {
                normal: Reach::Unreached,
                exceptional: state.exceptional.clone(),
                skipped: Reach::Unreached,
                const_branch: None,
            };
        };
        let mut normal = (**input).clone();
        let may_raise = self.ctx.exc_edges.exprs.contains(&expr_id);
        let collect_exc = may_raise || self.ctx.callee_exc.is_some();
        let mut step_exc = ExcSummary::default();
        let (out, aborted) = {
            let mut sink =
                StepSink { obs: None, exc: collect_exc.then_some(&mut step_exc), aborted: false };
            let out = self.ctx.eval_expr(expr_id.to_idx(), &mut normal, body, &mut sink);
            (out, sink.aborted)
        };
        if !aborted {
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
        }
        let mut exceptional = state.exceptional.clone();
        let can_fail = out.may_raise || out.const_bool.is_none() || aborted;
        let track_exc = may_raise && can_fail;
        if track_exc {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
            if let Reach::Reached(exc) = &mut exceptional {
                exc.join_exc_summary(&step_exc);
                if !aborted {
                    exc.join_safety_sets(&normal.sets);
                    exc.join_names_from(&normal.names);
                }
            }
        }
        if can_fail {
            self.ctx.record_callee_exc_snapshot(input);
            self.ctx.record_callee_exc_from_step(&step_exc, normal.sets.len());
            if !aborted {
                self.ctx.record_callee_exc_snapshot(&normal);
            }
        }
        if aborted {
            FlowState {
                normal: Reach::Unreached,
                exceptional,
                skipped: Reach::Unreached,
                const_branch: None,
            }
        } else {
            FlowState {
                normal: Reach::reached(normal),
                exceptional,
                skipped: Reach::Unreached,
                const_branch: out.const_bool,
            }
        }
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &RecordFlowState) -> RecordFlowState {
        transfer_flow_edge(edge_kind, state)
    }

    fn transfer_preproc_edge(
        &self,
        condition: LocalRange,
        taken: bool,
        state: &mut RecordFlowState,
    ) {
        transfer_flow_preproc_edge(self.ctx.preproc_choices, condition, taken, state);
    }

    fn transfer_loop_var_bind(
        &self,
        loop_var: BindingId,
        state: &mut RecordFlowState,
        body: &Body,
    ) {
        let Reach::Reached(input) = &state.normal else {
            state.skipped = Reach::Unreached;
            state.const_branch = None;
            return;
        };
        let is_for_each = self.ctx.for_each_vars.contains(&loop_var);
        let is_empty_for = self.ctx.empty_for_vars.contains(&loop_var);
        let skipped = if is_for_each { Reach::Reached(input.clone()) } else { Reach::Unreached };
        let mut normal = (**input).clone();
        let binding_name = &body.binding(loop_var).name;
        let item = if is_for_each {
            match normal.loop_collections.get(&loop_var).copied() {
                Some(Value::Set(set)) => Some(Value::Record(set)),
                Some(Value::MaybeSet(set)) => Some(Value::MaybeRecord(set)),
                Some(Value::AllSets) => {
                    normal.unknown(Value::AllSets);
                    None
                }
                _ => None,
            }
        } else {
            None
        };
        self.ctx.analyzer.store_binding_name(self.ctx.method_key, binding_name, item, &mut normal);
        let mut exceptional = state.exceptional.clone();
        if self.ctx.exc_edges.loop_vars.contains(&loop_var) {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
            if let Reach::Reached(exc) = &mut exceptional {
                exc.join_safety_sets(&normal.sets);
                exc.join_names_from(&normal.names);
            }
        }
        self.ctx.record_callee_exc_snapshot(&normal);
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
                if sink.aborted {
                    return;
                }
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
                if !sink.aborted {
                    state.return_value = ret;
                }
            }
            Stmt::Raise { value } => {
                if let Some(expr) = value {
                    let _ = self.eval_expr(*expr, state, body, sink);
                }
            }
            Stmt::Execute { expr } => {
                let _ = self.eval_expr(*expr, state, body, sink);
                if !sink.aborted {
                    state.unknown(Value::AllSets);
                }
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                let _ = self.eval_expr(*event, state, body, sink);
                if sink.aborted {
                    return;
                }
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
        if sink.aborted {
            return EvalOut::NONE;
        }
        match body.expr_idx(expr) {
            Expr::Literal(Literal::Bool(b)) => {
                EvalOut { value: None, const_bool: Some(*b), may_raise: false }
            }
            Expr::Literal(Literal::Number(n)) => {
                EvalOut { value: None, const_bool: Some(*n != 0.0), may_raise: false }
            }
            Expr::Missing | Expr::Literal(_) => EvalOut::PURE_NONE,
            Expr::Path(name) => EvalOut::value(self.lookup_name(name, state)),
            Expr::Field { base, field } => {
                let Some(base_val) = self.eval_expr(*base, state, body, sink).value else {
                    return EvalOut::NONE;
                };
                if sink.aborted {
                    return EvalOut::NONE;
                }
                EvalOut::value(self.member(base_val, field.as_str()))
            }
            Expr::Index { base, index } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                if sink.aborted {
                    return EvalOut::NONE;
                }
                let _ = self.eval_expr(*index, state, body, sink);
                if sink.aborted {
                    return EvalOut::NONE;
                }
                let Some(base_val) = base_val else {
                    return EvalOut::NONE;
                };
                let value = match (base_val, body.expr_idx(*index)) {
                    (Value::Set(set), _) => Some(Value::Record(set)),
                    (Value::MaybeSet(set), _) => Some(Value::MaybeRecord(set)),
                    (base_val, Expr::Literal(Literal::String(name))) => self.member(base_val, name),
                    (Value::AllSets, _) => {
                        state.escaped(Value::AllSets);
                        None
                    }
                    (
                        Value::ThisObject
                        | Value::Record(_)
                        | Value::MaybeRecord(_)
                        | Value::Conflict,
                        _,
                    ) => None,
                };
                EvalOut::value(value)
            }
            Expr::Call { callee, args } => match body.expr_idx(*callee) {
                Expr::Path(name) => {
                    let arg_vals = self.eval_args(body, args, state, sink);
                    if sink.aborted {
                        return EvalOut::NONE;
                    }
                    EvalOut::value(self.call_bare(name.as_str(), &arg_vals, state, sink))
                }
                Expr::Field { base, field } => EvalOut::value(self.method_call(
                    body,
                    MethodCallSite { call: expr, receiver: *base, method: field.as_str(), args },
                    state,
                    sink,
                )),
                _ => {
                    let _ = self.eval_expr(*callee, state, body, sink);
                    if sink.aborted {
                        return EvalOut::NONE;
                    }
                    let arg_vals = self.eval_args(body, args, state, sink);
                    if !sink.aborted {
                        pass_args_external(&arg_vals, state);
                    }
                    EvalOut::NONE
                }
            },
            Expr::MethodCall { receiver, method, args } => EvalOut::value(self.method_call(
                body,
                MethodCallSite { call: expr, receiver: *receiver, method: method.as_str(), args },
                state,
                sink,
            )),
            Expr::BinaryOp { lhs, rhs, op } => {
                let lhs_out = self.eval_expr(*lhs, state, body, sink);
                if sink.aborted {
                    return EvalOut::NONE;
                }
                match op {
                    BinaryOp::And => match lhs_out.const_bool {
                        Some(false) => EvalOut {
                            value: None,
                            const_bool: Some(false),
                            may_raise: lhs_out.may_raise,
                        },
                        Some(true) => {
                            let rhs_out = self.eval_expr(*rhs, state, body, sink);
                            EvalOut {
                                value: None,
                                const_bool: rhs_out.const_bool,
                                may_raise: lhs_out.may_raise
                                    || rhs_out.may_raise
                                    || rhs_out.const_bool.is_none(),
                            }
                        }
                        None => {
                            let mut rhs_state = state.clone();
                            let (rhs_out, rhs_aborted) = {
                                let mut rhs_sink = sink.reborrow();
                                let out = self.eval_expr(*rhs, &mut rhs_state, body, &mut rhs_sink);
                                (out, rhs_sink.aborted)
                            };
                            if !rhs_aborted {
                                state.join_in_place(&rhs_state);
                            }
                            let const_bool =
                                (rhs_aborted || rhs_out.const_bool == Some(false)).then_some(false);
                            EvalOut { value: None, const_bool, may_raise: true }
                        }
                    },
                    BinaryOp::Or => match lhs_out.const_bool {
                        Some(true) => EvalOut {
                            value: None,
                            const_bool: Some(true),
                            may_raise: lhs_out.may_raise,
                        },
                        Some(false) => {
                            let rhs_out = self.eval_expr(*rhs, state, body, sink);
                            EvalOut {
                                value: None,
                                const_bool: rhs_out.const_bool,
                                may_raise: lhs_out.may_raise
                                    || rhs_out.may_raise
                                    || rhs_out.const_bool.is_none(),
                            }
                        }
                        None => {
                            let mut rhs_state = state.clone();
                            let (rhs_out, rhs_aborted) = {
                                let mut rhs_sink = sink.reborrow();
                                let out = self.eval_expr(*rhs, &mut rhs_state, body, &mut rhs_sink);
                                (out, rhs_sink.aborted)
                            };
                            if !rhs_aborted {
                                state.join_in_place(&rhs_state);
                            }
                            let const_bool =
                                (rhs_aborted || rhs_out.const_bool == Some(true)).then_some(true);
                            EvalOut { value: None, const_bool, may_raise: true }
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
                if sink.aborted {
                    return EvalOut::NONE;
                }
                let const_bool =
                    (*op == UnaryOp::Not).then(|| inner_out.const_bool.map(|b| !b)).flatten();
                EvalOut {
                    value: None,
                    const_bool,
                    may_raise: inner_out.may_raise || const_bool.is_none(),
                }
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                let cond = self.eval_expr(*condition, state, body, sink);
                if sink.aborted {
                    return EvalOut::NONE;
                }
                match cond.const_bool {
                    Some(true) => {
                        let mut out = self.eval_expr(*then_expr, state, body, sink);
                        out.may_raise |= cond.may_raise;
                        out
                    }
                    Some(false) => {
                        let mut out = self.eval_expr(*else_expr, state, body, sink);
                        out.may_raise |= cond.may_raise;
                        out
                    }
                    None => {
                        let mut then_state = state.clone();
                        let (then_out, then_aborted) = {
                            let mut then_sink = sink.reborrow();
                            let out =
                                self.eval_expr(*then_expr, &mut then_state, body, &mut then_sink);
                            (out, then_sink.aborted)
                        };
                        let mut else_state = state.clone();
                        let (else_out, else_aborted) = {
                            let mut else_sink = sink.reborrow();
                            let out =
                                self.eval_expr(*else_expr, &mut else_state, body, &mut else_sink);
                            (out, else_sink.aborted)
                        };
                        match (then_aborted, else_aborted) {
                            (true, true) => {
                                sink.aborted = true;
                                EvalOut::NONE
                            }
                            (true, false) => {
                                *state = else_state;
                                EvalOut { may_raise: true, ..else_out }
                            }
                            (false, true) => {
                                *state = then_state;
                                EvalOut { may_raise: true, ..then_out }
                            }
                            (false, false) => {
                                then_state.join_in_place(&else_state);
                                let value = then_state.join_values(then_out.value, else_out.value);
                                *state = then_state;
                                let const_bool = (then_out.const_bool == else_out.const_bool)
                                    .then_some(then_out.const_bool)
                                    .flatten();
                                EvalOut { value, const_bool, may_raise: true }
                            }
                        }
                    }
                }
            }
            Expr::New { args, .. } | Expr::Array(args) => {
                let vals = self.eval_args(body, args, state, sink);
                if !sink.aborted {
                    for (_, value) in vals {
                        if let Some(value) = value {
                            state.escaped(value);
                        }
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
        let mut out = Vec::with_capacity(args.len());
        for &arg in args {
            let val = self.eval_expr(arg, state, body, sink).value;
            out.push((arg, val));
            if sink.aborted {
                break;
            }
        }
        out
    }

    fn lookup_name(&self, name: &hir_def::Name, state: &State) -> Option<Value> {
        let key = folded(name.as_str());
        if let Some(&value) = state.names.get(&key) {
            return Some(value);
        }
        let value = if is_records(name.as_str()) {
            Value::AllSets
        } else if is_this_object(name.as_str()) {
            Value::ThisObject
        } else {
            return None;
        };
        (!self.analyzer.is_declared_in(self.method_key, &key)
            && !self.analyzer.is_module_variable(name))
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
            Expr::Path(_) => self.analyzer.store_path(self.method_key, body, target, value, state),
            Expr::Field { base, field } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                if sink.aborted {
                    return;
                }
                self.store_member(base_val, Some(field.as_str()), state);
                if let Some(value) = value {
                    state.escaped(value);
                }
            }
            Expr::Index { base, index } => {
                let base_val = self.eval_expr(*base, state, body, sink).value;
                if sink.aborted {
                    return;
                }
                let _ = self.eval_expr(*index, state, body, sink);
                if sink.aborted {
                    return;
                }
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
                if !sink.aborted {
                    if let Some(value) = value {
                        state.escaped(value);
                    }
                }
            }
        }
    }

    fn store_member(&self, base: Option<Value>, member: Option<&str>, state: &mut State) {
        match (base, member) {
            (Some(Value::Record(set)), Some(field)) => self.field_assigned(set, field, true, state),
            (Some(Value::MaybeRecord(set)), Some(field)) => {
                self.field_assigned(set, field, false, state)
            }
            (Some(Value::Set(_) | Value::MaybeSet(_)), Some(property))
                if is_one_of(property, NEUTRAL_PROPERTIES) => {}
            (
                Some(
                    value @ (Value::Record(_)
                    | Value::MaybeRecord(_)
                    | Value::Set(_)
                    | Value::MaybeSet(_)
                    | Value::AllSets),
                ),
                _,
            ) => state.changed(value),
            (Some(Value::ThisObject | Value::Conflict) | None, _) => {}
        }
    }

    /// A resource and an attribute live in the main table only; a dimension, period, or
    /// calculation type decides the actual action period.
    fn field_assigned(&self, set: usize, field: &str, certain_record: bool, state: &mut State) {
        let register = &self.analyzer.registers[set];
        if register.resources().iter().any(|it| eq_ignore_case(it.name(), field)) {
            if certain_record {
                state.calculated(set);
            }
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
        if !self.analyzer.relevant.contains(&key)
            && !self.analyzer.has_visited(key)
            && args.iter().all(|(_, value)| value.is_none())
        {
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
        let ret = self.analyzer.run_method(key, state, args, &mut sub_sink);
        if sub_sink.aborted {
            sink.aborted = true;
        }
        ret
    }

    fn method_call(
        &self,
        body: &Body,
        site: MethodCallSite<'_>,
        state: &mut State,
        sink: &mut StepSink<'_>,
    ) -> Option<Value> {
        let receiver_value = self.eval_expr(site.receiver, state, body, sink).value;
        if sink.aborted {
            return None;
        }
        let values = self.eval_args(body, site.args, state, sink);
        if sink.aborted {
            return None;
        }
        if is_one_of(site.method, WRITE) {
            match receiver_value {
                Some(Value::ThisObject) => {
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, site.call, None, false);
                    }
                    return self.call_bare(site.method, &values, state, sink);
                }
                Some(value @ (Value::Set(set) | Value::MaybeSet(set))) => {
                    self.handle_write(
                        site.call,
                        value,
                        set,
                        WriteMode::of(body, site.args),
                        state,
                        sink.obs.as_deref_mut(),
                    );
                    return None;
                }
                Some(Value::AllSets) => {
                    pass_args_external(&values, state);
                    state.unknown(Value::AllSets);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, site.call, None, false);
                    }
                    return None;
                }
                Some(record @ (Value::Record(_) | Value::MaybeRecord(_))) => {
                    pass_args_external(&values, state);
                    state.changed(record);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, site.call, None, false);
                    }
                    return None;
                }
                Some(Value::Conflict) | None => {
                    if let Some(set) = self.set_behind(body, site.receiver, state) {
                        state.unknown(set);
                    }
                    pass_args_external(&values, state);
                    if let Some(obs) = sink.obs.as_deref_mut() {
                        obs.record(self.method_key, site.call, None, false);
                    }
                    return None;
                }
            }
        }

        match receiver_value {
            Some(Value::ThisObject) => return self.call_bare(site.method, &values, state, sink),
            Some(value @ (Value::Set(set) | Value::MaybeSet(set))) => {
                if is_one_of(site.method, READ_ONLY) {
                    return None;
                }
                if is_one_of(site.method, GET_RECORD) {
                    return Some(match value {
                        Value::Set(_) => Value::Record(set),
                        _ => Value::MaybeRecord(set),
                    });
                }
                if is_one_of(site.method, LOAD_COLUMN) {
                    match site.args.get(1).map(|&field| body.expr_idx(field)) {
                        Some(Expr::Literal(Literal::String(field))) => {
                            self.field_assigned(set, field, matches!(value, Value::Set(_)), state)
                        }
                        _ => state.changed(value),
                    }
                    return None;
                }
                pass_args_external(&values, state);
                state.changed(value);
                return is_one_of(site.method, ADD_RECORD).then_some(match value {
                    Value::Set(_) => Value::Record(set),
                    _ => Value::MaybeRecord(set),
                });
            }
            Some(Value::AllSets) => {
                pass_args_external(&values, state);
                state.unknown(Value::AllSets);
                state.escaped(Value::AllSets);
            }
            Some(record @ (Value::Record(_) | Value::MaybeRecord(_))) => {
                pass_args_external(&values, state);
                state.changed(record);
            }
            Some(Value::Conflict) | None => {
                if let Some(set) = self.set_behind(body, site.receiver, state) {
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
            Expr::Path(name) => self.lookup_name(name, state),
            Expr::Field { base, field } => {
                self.member(self.place(body, *base, state)?, field.as_str())
            }
            _ => None,
        }
    }
}
