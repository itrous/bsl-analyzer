//! Interprocedural CFG dataflow detecting repeated full writes of a document's calculation
//! register record sets after only resources changed since the previous full write.
//!
//! For each method of a document's object module, solves forward flow over the method's
//! [`BodyFlow::cfg`] using [`DataflowSolver`] and [`FlowState`] (handling branches, loops,
//! `Try`/`Except`/`Raise`, and `#Если` preprocessor branches pruned to the module's possible
//! execution environments), following `Движения.<Регистр>` across local variables, by-ref
//! parameters, return values, and intra-module calls.

mod state;
mod transfer;

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use bsl_metadata::{MdoType, ModuleType, Register};
use cfg::{CfgEdgeType, CfgVertex};
use dataflow::{DataflowSolver, Direction};
use hir_def::body::Body;
use hir_def::call_graph::{CallTarget, CallerId};
use hir_def::execution_env::{module_base_env, EnvFlags, EnvOptions};
use hir_def::hir::{Expr, ExprIdx, Literal, Stmt};
use hir_def::module_interface::ModuleInterface;
use hir_def::preproc_condition::PreprocCondition;
use hir_def::{
    BindingId, ExprId, IdConversion, LocalRange, MethodId, MethodIdInput, MethodKey, ModuleId,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::eq_ignore_case;
use vfs::FileId;

use self::state::{
    folded, is_records, is_this_object, pass_args_external, ExcSummary, Observations,
    RecordFlowState, State, Value,
};
use self::transfer::{MethodFlowCtx, RecordFlowTransfer, StepSink};
use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::query_text_dataflow::collect_exc_edges;
use crate::query_text_dataflow_state::{transfer_flow_edge, FlowState, Reach};

const WORK_BUDGET: usize = 500_000;
const CALL_DEPTH_LIMIT: usize = 32;

/// A repeated full write of a calculation register record set that rebuilds the actual action
/// period even though only resources changed since the previous full write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedCalculationRegisterWrite {
    pub method: MethodKey,
    pub call: ExprId,
    pub register_name: String,
}

/// Computes repeated full writes of calculation register record sets with an action period in
/// `file_id` (only for document object modules).
pub fn calculation_register_repeated_full_writes(
    db: &dyn HirDatabase,
    file_id: FileId,
) -> Vec<RepeatedCalculationRegisterWrite> {
    let module = ModuleId::new(file_id);
    let metadata = db.module_metadata(module);
    let registers = registers_with_action_period(db, file_id, &metadata);
    if registers.is_empty() {
        return Vec::new();
    }
    let module_envs = module_base_env(&metadata, &EnvOptions::all_runtimes());

    let bodies = db.module_bodies_ref(module);
    let interface = db.module_interface(module);
    let summary = db.module_call_summary(module);

    let unreadable_methods: FxHashSet<MethodKey> = bodies
        .iter_bodies()
        .filter(|(_, body)| is_unreadable_body(body))
        .map(|(key, _)| key)
        .collect();

    let mut called: FxHashSet<MethodKey> = FxHashSet::default();
    let mut called_from_unanalyzed: FxHashSet<MethodKey> = FxHashSet::default();
    let mut call_edges: Vec<(MethodKey, MethodKey)> = Vec::new();
    for edge in &summary.call_edges {
        let callee = match &edge.target {
            CallTarget::Local { callee_local_id } => *callee_local_id,
            CallTarget::ThisObjectMethod { method_name } => MethodKey::first(method_name.as_str()),
            _ => continue,
        };
        if bodies.body(callee).is_none() {
            continue;
        }
        match edge.caller {
            CallerId::Method(caller) => {
                call_edges.push((caller, callee));
                if unreadable_methods.contains(&caller) {
                    called_from_unanalyzed.insert(callee);
                } else {
                    called.insert(callee);
                }
            }
            CallerId::ModuleCode => {
                called_from_unanalyzed.insert(callee);
            }
        }
    }

    let mut relevant: FxHashSet<MethodKey> = FxHashSet::default();
    for (key, body) in bodies.iter_bodies() {
        let touches_records = body.exprs_iter().any(|(_, expr)| {
            matches!(
                expr,
                Expr::Path(name) if is_records(name.as_str()) || is_this_object(name.as_str())
            )
        });
        if touches_records {
            relevant.insert(key);
        }
    }
    loop {
        let before = relevant.len();
        for &(caller, callee) in &call_edges {
            if relevant.contains(&callee) || relevant.contains(&caller) {
                relevant.insert(caller);
                relevant.insert(callee);
            }
        }
        if relevant.len() == before {
            break;
        }
    }

    let analyzer = ModuleAnalyzer {
        db,
        module,
        module_envs,
        bodies,
        interface: &interface,
        registers: &registers,
        relevant,
        declared_names: RefCell::new(FxHashMap::default()),
        visited: RefCell::new(FxHashSet::default()),
        stack: RefCell::new(Vec::new()),
        remaining_work: Cell::new(WORK_BUDGET),
        budget_exhausted: Cell::new(false),
    };
    let mut observations = Observations::default();
    let is_called_from_outside = |key: MethodKey| {
        let ambiguous = interface
            .find_method_by_key(key)
            .is_some_and(|method| bodies.body(MethodKey::nth(method.name.as_str(), 1)).is_some());
        !called.contains(&key)
            || called_from_unanalyzed.contains(&key)
            || ambiguous
            || interface.find_method_by_key(key).is_none_or(|method| method.is_export)
    };

    let mut roots_run: FxHashSet<MethodKey> = FxHashSet::default();
    for (key, _) in bodies.iter_bodies() {
        if !is_called_from_outside(key) || !analyzer.relevant.contains(&key) {
            continue;
        }
        roots_run.insert(key);
        let mut entry = State::new(registers.len());
        let mut sink = StepSink { obs: Some(&mut observations), exc: None, aborted: false };
        let _ = analyzer.run_method(key, &mut entry, &[], &mut sink);
        if analyzer.budget_exhausted.get() {
            return Vec::new();
        }
    }

    loop {
        let extra_roots: Vec<MethodKey> = analyzer
            .visited
            .borrow()
            .iter()
            .copied()
            .filter(|&key| !roots_run.contains(&key) && is_called_from_outside(key))
            .collect();
        if extra_roots.is_empty() {
            break;
        }
        for key in extra_roots {
            roots_run.insert(key);
            let mut entry = State::new(registers.len());
            let mut sink = StepSink { obs: Some(&mut observations), exc: None, aborted: false };
            let _ = analyzer.run_method(key, &mut entry, &[], &mut sink);
            if analyzer.budget_exhausted.get() {
                return Vec::new();
            }
        }
    }

    observations
        .writes
        .into_iter()
        .filter(|w| w.always_repeats)
        .filter_map(|w| {
            let reg_idx = w.register?;
            Some(RepeatedCalculationRegisterWrite {
                method: w.method,
                call: ExprId::from_idx(w.call),
                register_name: registers[reg_idx].name().to_string(),
            })
        })
        .collect()
}

fn collect_declared_names(body: &Body) -> FxHashSet<String> {
    let mut names: FxHashSet<String> =
        body.params().map(|param| folded(body.binding(param).name.as_str())).collect();
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::VarDecl { bindings } = stmt {
            for &binding in bindings.iter() {
                names.insert(folded(body.binding_idx(binding).name.as_str()));
            }
        }
    }
    names
}

fn is_unreadable_body(body: &Body) -> bool {
    body.is_lowering_incomplete()
        || body.has_torn_conditionals()
        || body.has_extension_insert()
        || body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Goto(_)))
}

fn fold_preproc_condition(cond: &PreprocCondition, envs: EnvFlags) -> Option<bool> {
    if envs.is_empty() || cond.mentions_mobile_app() {
        return None;
    }
    let mut verdict: Option<bool> = None;
    for env in envs.iter() {
        let val = cond.eval(env)?;
        match verdict {
            None => verdict = Some(val),
            Some(prev) if prev != val => return None,
            Some(_) => {}
        }
    }
    verdict
}

/// The calculation registers with an action period among those the document of this object module
/// writes. A name shared with a register of another kind does not say which one is meant.
fn registers_with_action_period(
    db: &dyn HirDatabase,
    file_id: FileId,
    metadata: &hir_def::ModuleMetadata,
) -> Vec<Arc<Register>> {
    if metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    let Some(document) = metadata.mdo.as_ref().filter(|it| it.mdo_type == MdoType::Document) else {
        return Vec::new();
    };
    let effective_doc = db.resolve_metadata_object(file_id, MdoType::Document, &document.name);
    let records = effective_doc.as_deref().unwrap_or(document.as_ref()).register_records();
    records
        .iter()
        .filter(|(kind, name)| {
            *kind == MdoType::CalculationRegister
                && records.iter().filter(|(_, other)| eq_ignore_case(other, name)).count() == 1
        })
        .filter_map(|(kind, name)| db.resolve_register(file_id, *kind, name))
        .filter(|register| register.action_period() == Some(true))
        .collect()
}

struct ModuleAnalyzer<'a> {
    db: &'a dyn HirDatabase,
    module: ModuleId,
    module_envs: EnvFlags,
    bodies: &'a hir_def::ModuleBodies,
    interface: &'a ModuleInterface,
    registers: &'a [Arc<Register>],
    relevant: FxHashSet<MethodKey>,
    declared_names: RefCell<FxHashMap<MethodKey, FxHashSet<String>>>,
    visited: RefCell<FxHashSet<MethodKey>>,
    stack: RefCell<Vec<MethodKey>>,
    remaining_work: Cell<usize>,
    budget_exhausted: Cell<bool>,
}

impl ModuleAnalyzer<'_> {
    fn spend(&self, units: usize) -> bool {
        let left = self.remaining_work.get();
        if units > left {
            self.remaining_work.set(0);
            self.budget_exhausted.set(true);
            false
        } else {
            self.remaining_work.set(left - units);
            true
        }
    }

    fn run_method(
        &self,
        key: MethodKey,
        state: &mut State,
        args: &[(ExprIdx, Option<Value>)],
        sink: &mut StepSink<'_>,
    ) -> Option<Value> {
        let body_arc = self.bodies.body_arc(key)?;
        let body = body_arc.as_ref();
        self.visited.borrow_mut().insert(key);
        self.declared_names.borrow_mut().entry(key).or_insert_with(|| collect_declared_names(body));

        if is_unreadable_body(body) {
            pass_args_external(args, state);
            state.unknown(Value::AllSets);
            state.escaped(Value::AllSets);
            if let Some(exc) = sink.exc.as_deref_mut() {
                exc.join_safety_sets(&state.sets);
            }
            return None;
        }

        let caller_names = std::mem::take(&mut state.names);
        let caller_loops = std::mem::take(&mut state.loop_collections);
        let caller_return = state.return_value.take();
        for (param, (_, value)) in body.params().zip(args) {
            state.set_name(folded(body.binding(param).name.as_str()), *value);
        }

        self.stack.borrow_mut().push(key);
        let flow = BodyFlow::for_method(
            self.db,
            MethodIdInput::new(self.db, MethodId { module: self.module, local_id: key }),
            body_arc,
        );
        let cfg = flow.cfg(self.db);
        let exc_edges = collect_exc_edges(&cfg);

        let mut for_each_vars = FxHashSet::default();
        let mut for_each_collection_of = FxHashMap::default();
        let mut empty_for_vars = FxHashSet::default();
        let mut preproc_choices: FxHashMap<LocalRange, bool> = FxHashMap::default();
        for (_, stmt) in body.stmts_iter() {
            match stmt {
                Stmt::ForEach { var, collection, .. } => {
                    let binding = BindingId::from_idx(*var);
                    for_each_vars.insert(binding);
                    for_each_collection_of.insert(ExprId::from_idx(*collection), binding);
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
                Stmt::PreprocIf(preproc) => {
                    if let Some(val) = fold_preproc_condition(&preproc.condition, self.module_envs)
                    {
                        preproc_choices.insert(preproc.condition_range, val);
                    }
                    for ((cond_range, _, _), cond) in
                        preproc.elsif_branches.iter().zip(preproc.elsif_conditions.iter())
                    {
                        if let Some(val) = fold_preproc_condition(cond, self.module_envs) {
                            preproc_choices.insert(*cond_range, val);
                        }
                    }
                }
                _ => {}
            }
        }

        let by_ref_param_names: Vec<String> = body
            .params()
            .filter_map(|param| {
                let binding = body.binding(param);
                (!binding.is_val).then(|| folded(binding.name.as_str()))
            })
            .collect();

        let track_callee_exc = sink.exc.is_some();
        let callee_exc_cell = RefCell::new(ExcSummary::default());
        let method_ctx = MethodFlowCtx {
            analyzer: self,
            method_key: key,
            exc_edges: &exc_edges,
            for_each_vars: &for_each_vars,
            for_each_collection_of: &for_each_collection_of,
            empty_for_vars: &empty_for_vars,
            preproc_choices: &preproc_choices,
            by_ref_param_names: &by_ref_param_names,
            callee_exc: track_callee_exc.then_some(&callee_exc_cell),
        };

        let max_iterations = cfg.vertex_count().saturating_mul(16).max(4096);
        let mut solver = DataflowSolver::new(
            Arc::clone(&cfg),
            body.clone(),
            RecordFlowTransfer { ctx: method_ctx },
        );
        solver.set_direction(Direction::Forward);
        solver.set_max_iterations(max_iterations);
        let mut spend = |units: usize| self.spend(units);
        let solved =
            if solver.set_bottom_factory_with_work(RecordFlowState::unreached, 1, &mut spend) {
                solver.set_initial_state(RecordFlowState::entering(Reach::reached(state.clone())));
                solver.solve_with_work(&mut spend).filter(|res| res.converged())
            } else {
                None
            };

        let Some(result) = solved else {
            self.stack.borrow_mut().pop();
            self.budget_exhausted.set(true);
            state.names = caller_names;
            state.loop_collections = caller_loops;
            state.return_value = caller_return;
            pass_args_external(args, state);
            state.unknown(Value::AllSets);
            state.escaped(Value::AllSets);
            if let Some(exc) = sink.exc.as_deref_mut() {
                exc.join_safety_sets(&state.sets);
            }
            return None;
        };

        if let Some(obs) = sink.obs.as_deref_mut() {
            for block_idx in cfg.reverse_postorder() {
                let Some(FlowState { normal: Reach::Reached(entry_state), .. }) =
                    result.block_in(block_idx)
                else {
                    continue;
                };
                let Some(vertex) = cfg.vertex(block_idx) else {
                    continue;
                };
                let mut replay = (**entry_state).clone();
                let mut replay_sink = StepSink { obs: Some(obs), exc: None, aborted: false };
                match vertex {
                    CfgVertex::BasicBlock(block) => {
                        for &stmt_id in block.statements() {
                            method_ctx.step_stmt(
                                stmt_id.into_raw(),
                                &mut replay,
                                body,
                                &mut replay_sink,
                            );
                            if replay_sink.aborted {
                                break;
                            }
                        }
                    }
                    CfgVertex::Conditional(cond) => {
                        let _ = method_ctx.eval_expr(
                            cond.condition.to_idx(),
                            &mut replay,
                            body,
                            &mut replay_sink,
                        );
                    }
                    CfgVertex::WhileHeader(header) => {
                        let _ = method_ctx.eval_expr(
                            header.condition.to_idx(),
                            &mut replay,
                            body,
                            &mut replay_sink,
                        );
                    }
                    CfgVertex::LoopEntry(entry) => {
                        for &root in entry.roots() {
                            let out = method_ctx.eval_expr(
                                root.to_idx(),
                                &mut replay,
                                body,
                                &mut replay_sink,
                            );
                            if replay_sink.aborted {
                                break;
                            }
                            if let Some(&loop_var) = method_ctx.for_each_collection_of.get(&root) {
                                match out.value {
                                    Some(val) => {
                                        replay.loop_collections.insert(loop_var, val);
                                    }
                                    None => {
                                        replay.loop_collections.remove(&loop_var);
                                    }
                                }
                            }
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

        self.stack.borrow_mut().pop();
        let caller_key = self.stack.borrow().last().copied();
        let caller_body = caller_key.and_then(|k| self.bodies.body(k));

        if let Some(parent_exc) = sink.exc.as_deref_mut() {
            let mut callee_exc = callee_exc_cell.into_inner();
            for (pred, edge_kind) in cfg.incoming_edges(cfg.exit()) {
                if *edge_kind != CfgEdgeType::Exception {
                    continue;
                }
                if let Some(pred_out) = result.block_out(pred) {
                    if let Reach::Reached(s) = &pred_out.exceptional {
                        callee_exc.join_safety_sets(&s.sets);
                        for name in &by_ref_param_names {
                            let val = s.names.get(name).copied();
                            callee_exc.join_name(name.clone(), val, s.sets.len());
                        }
                    }
                }
            }
            if let Some(sets) = &callee_exc.sets {
                parent_exc.join_safety_sets(sets);
            }
            if let Some((caller_key, caller_body)) = caller_key.zip(caller_body) {
                let set_count = self.registers.len();
                for (param, (arg, before)) in body.params().zip(args) {
                    let binding = body.binding(param);
                    let Some(&after) = callee_exc.names.get(&folded(binding.name.as_str())) else {
                        continue;
                    };
                    if !binding.is_val
                        && after != *before
                        && matches!(caller_body.expr_idx(*arg), Expr::Path(_))
                    {
                        self.store_path_exc(
                            caller_key,
                            caller_body,
                            *arg,
                            after,
                            parent_exc,
                            set_count,
                        );
                    }
                }
            }
        }

        let mut normal_exit = Reach::Unreached;
        for (pred, edge_kind) in cfg.incoming_edges(cfg.exit()) {
            if matches!(*edge_kind, CfgEdgeType::Exception | CfgEdgeType::Unexecutable) {
                continue;
            }
            if let Some(pred_out) = result.block_out(pred) {
                let transferred = transfer_flow_edge(*edge_kind, pred_out);
                normal_exit.join_in_place(&transferred.normal);
            }
        }

        let exit_state = match normal_exit {
            Reach::Reached(s) => Some((*s).clone()),
            Reach::Unreached => None,
        };

        let Some(mut exit_state) = exit_state else {
            // Method never returns normally (e.g. always raises); stop the caller's normal path.
            state.names = caller_names;
            state.loop_collections = caller_loops;
            state.return_value = caller_return;
            sink.aborted = true;
            return None;
        };

        let ret_val = exit_state.return_value.take();
        let callee_names = std::mem::replace(&mut exit_state.names, caller_names);
        exit_state.loop_collections = caller_loops;
        exit_state.return_value = caller_return;
        *state = exit_state;

        // A parameter without `Знач` writes back into the caller's variable.
        if let Some((caller_key, caller_body)) = caller_key.zip(caller_body) {
            for (param, (arg, before)) in body.params().zip(args) {
                let binding = body.binding(param);
                let after = callee_names.get(&folded(binding.name.as_str())).copied();
                if !binding.is_val
                    && after != *before
                    && matches!(caller_body.expr_idx(*arg), Expr::Path(_))
                {
                    self.store_path(caller_key, caller_body, *arg, after, state);
                }
            }
        }

        ret_val
    }

    fn is_module_variable(&self, name: &hir_def::Name) -> bool {
        self.interface.find_variable(name).is_some()
    }

    fn is_declared_in(&self, method_key: MethodKey, folded_name: &str) -> bool {
        self.declared_names
            .borrow()
            .get(&method_key)
            .is_some_and(|names| names.contains(folded_name))
    }

    fn store_binding_name(
        &self,
        method_key: MethodKey,
        name: &hir_def::Name,
        value: Option<Value>,
        state: &mut State,
    ) {
        let key = folded(name.as_str());
        if self.is_module_variable(name) && !self.is_declared_in(method_key, &key) {
            if let Some(value) = value {
                state.escaped(value);
            }
        } else {
            state.set_name(key, value);
        }
    }

    fn store_path(
        &self,
        method_key: MethodKey,
        body: &Body,
        target: ExprIdx,
        value: Option<Value>,
        state: &mut State,
    ) {
        if let Expr::Path(name) = body.expr_idx(target) {
            self.store_binding_name(method_key, name, value, state);
        }
    }

    fn store_path_exc(
        &self,
        method_key: MethodKey,
        body: &Body,
        target: ExprIdx,
        value: Option<Value>,
        exc: &mut ExcSummary,
        set_count: usize,
    ) {
        if let Expr::Path(name) = body.expr_idx(target) {
            let key = folded(name.as_str());
            if self.is_module_variable(name) && !self.is_declared_in(method_key, &key) {
                if let Some(value) = value {
                    exc.escape_value(value, set_count);
                }
            } else {
                exc.join_name(key, value, set_count);
            }
        }
    }
}
