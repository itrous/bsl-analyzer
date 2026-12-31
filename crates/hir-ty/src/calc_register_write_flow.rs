//! Interprocedural CFG dataflow detecting repeated full writes of a document's calculation
//! register record sets after only resources changed since the previous full write.
//!
//! For each method of a document's object module, solves forward flow over the method's
//! [`BodyFlow::cfg`] using [`DataflowSolver`] and [`FlowState`] (handling branches, loops,
//! `Try`/`Except`/`Raise`, and `#Если` preprocessor branches), following `Движения.<Регистр>`
//! across local variables, by-ref parameters, return values, and intra-module calls.

mod state;
mod transfer;

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use bsl_metadata::{MdoType, ModuleType, Register};
use cfg::{CfgEdgeType, CfgVertex};
use dataflow::{DataflowSolver, Direction};
use hir_def::body::Body;
use hir_def::call_graph::{CallTarget, CallerId};
use hir_def::hir::{Expr, ExprIdx, Literal, Stmt};
use hir_def::module_interface::ModuleInterface;
use hir_def::{BindingId, ExprId, IdConversion, MethodId, MethodIdInput, MethodKey, ModuleId};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::eq_ignore_case;
use vfs::FileId;

use self::state::{
    folded, is_declared, is_records, is_this_object, join_sets_opt, Facts, Observations,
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
    let registers = registers_with_action_period(db, file_id, module);
    if registers.is_empty() {
        return Vec::new();
    }

    let bodies = db.module_bodies_ref(module);
    let interface = db.module_interface(module);
    let summary = db.module_call_summary(module);

    let mut called: FxHashSet<MethodKey> = FxHashSet::default();
    let mut call_edges: Vec<(MethodKey, MethodKey)> = Vec::new();
    for edge in &summary.call_edges {
        let (CallerId::Method(caller), CallTarget::Local { callee_local_id }) =
            (edge.caller, &edge.target)
        else {
            continue;
        };
        let callee = *callee_local_id;
        if bodies.body(callee).is_some() {
            called.insert(callee);
            call_edges.push((caller, callee));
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
        bodies,
        interface: &interface,
        registers: &registers,
        relevant,
        stack: RefCell::new(Vec::new()),
        remaining_work: Cell::new(WORK_BUDGET),
        budget_exhausted: Cell::new(false),
    };
    let mut observations = Observations::default();

    for (key, _) in bodies.iter_bodies() {
        let called_from_outside = !called.contains(&key)
            || interface.find_method_by_key(key).is_none_or(|method| method.is_export);
        if !called_from_outside || !analyzer.relevant.contains(&key) {
            continue;
        }
        let mut entry = State::new(registers.len());
        let mut sink = StepSink { obs: Some(&mut observations), exc_sets: None };
        let _ = analyzer.run_method(key, &mut entry, &[], &mut sink);
        if analyzer.budget_exhausted.get() {
            return Vec::new();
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

/// The calculation registers with an action period among those the document of this object module
/// writes. A name shared with a register of another kind does not say which one is meant.
fn registers_with_action_period(
    db: &dyn HirDatabase,
    file_id: FileId,
    module: ModuleId,
) -> Vec<Arc<Register>> {
    let metadata = db.module_metadata(module);
    if metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    let Some(document) = metadata.mdo.as_ref().filter(|it| it.mdo_type == MdoType::Document) else {
        return Vec::new();
    };
    let records = document.register_records();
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
    bodies: &'a hir_def::ModuleBodies,
    interface: &'a ModuleInterface,
    registers: &'a [Arc<Register>],
    relevant: FxHashSet<MethodKey>,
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

        let unreadable = body.is_lowering_incomplete()
            || body.has_torn_conditionals()
            || body.has_extension_insert()
            || body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::Goto(_)));
        if unreadable {
            state.unknown(Value::AllSets);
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
                _ => {}
            }
        }

        let track_nested_exc = sink.exc_sets.is_some();
        let nested_exc_cell = RefCell::new(None);
        let method_ctx = MethodFlowCtx {
            analyzer: self,
            method_key: key,
            exc_edges: &exc_edges,
            for_each_vars: &for_each_vars,
            for_each_collection_of: &for_each_collection_of,
            empty_for_vars: &empty_for_vars,
            nested_exc_sets: track_nested_exc.then_some(&nested_exc_cell),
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
            state.unknown(Value::AllSets);
            return None;
        };

        if let Some(obs) = sink.obs.as_deref_mut() {
            let mut replay_sink = StepSink { obs: Some(obs), exc_sets: None };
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
                match vertex {
                    CfgVertex::BasicBlock(block) => {
                        for &stmt_id in block.statements() {
                            method_ctx.step_stmt(
                                stmt_id.into_raw(),
                                &mut replay,
                                body,
                                &mut replay_sink,
                            );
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

        let need_callee_exc_sets = sink.exc_sets.is_some() || normal_exit == Reach::Unreached;
        let callee_exc_sets = if need_callee_exc_sets {
            let mut acc: Option<Vec<Facts>> = nested_exc_cell.into_inner();
            for block_idx in cfg.graph().node_indices() {
                let Some(flow_state) = result.block_out(block_idx) else {
                    continue;
                };
                for reach in [&flow_state.normal, &flow_state.exceptional] {
                    if let Reach::Reached(s) = reach {
                        join_sets_opt(&mut acc, &s.sets);
                    }
                }
            }
            acc
        } else {
            None
        };
        if let (Some(parent_exc), Some(sets)) = (sink.exc_sets.as_deref_mut(), &callee_exc_sets) {
            join_sets_opt(parent_exc, sets);
        }

        let exit_state = match normal_exit {
            Reach::Reached(s) => Some((*s).clone()),
            Reach::Unreached => None,
        };

        let Some(mut exit_state) = exit_state else {
            // Method never returns normally (e.g. always raises); carry any record-set changes
            // observed before the raise while restoring the caller frame.
            if let Some(sets) = callee_exc_sets {
                state.join_sets(&sets);
            }
            state.names = caller_names;
            state.loop_collections = caller_loops;
            state.return_value = caller_return;
            return None;
        };

        let ret_val = exit_state.return_value.take();
        let callee_names = std::mem::replace(&mut exit_state.names, caller_names);
        exit_state.loop_collections = caller_loops;
        exit_state.return_value = caller_return;
        *state = exit_state;

        // A parameter without `Знач` writes back into the caller's variable.
        let caller_key = self.stack.borrow().last().copied();
        if let Some(caller_body) = caller_key.and_then(|k| self.bodies.body(k)) {
            for (param, (arg, before)) in body.params().zip(args) {
                let binding = body.binding(param);
                let after = callee_names.get(&folded(binding.name.as_str())).copied();
                if !binding.is_val
                    && after != *before
                    && matches!(caller_body.expr_idx(*arg), Expr::Path(_))
                {
                    self.store_path(caller_body, *arg, after, state);
                }
            }
        }

        ret_val
    }

    fn is_module_variable(&self, name: &hir_def::Name) -> bool {
        self.interface.find_variable(name).is_some()
    }

    fn store_path(&self, body: &Body, target: ExprIdx, value: Option<Value>, state: &mut State) {
        if let Expr::Path(name) = body.expr_idx(target) {
            if self.is_module_variable(name) && !is_declared(body, name.as_str()) {
                if let Some(value) = value {
                    state.escaped(value);
                }
            } else {
                state.set_name(folded(name.as_str()), value);
            }
        }
    }
}
