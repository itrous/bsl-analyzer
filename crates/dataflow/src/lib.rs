pub mod catch_outcome;
pub mod definite_init;
pub mod effect_summary;
pub mod guard_predicates;
pub mod path_terminates;
pub mod reaching_defs;
pub mod security_state;
pub mod temp_resource;
pub mod value_state;

use cfg::{CfgEdgeType, ControlFlowGraph};
use hir_def::{body::Body, hir::StmtIdx, Expr, Literal, Stmt, UnaryOp};
use la_arena::RawIdx;
use petgraph::graph::NodeIndex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

pub const DEFAULT_MAX_ITERATIONS: usize = 10000;

/// Heap bytes of a `Vec`/`Box<[T]>` backing store holding `len` elements, counted
/// at element granularity (spare capacity ignored). Shared by the crate's
/// `estimated_heap` Salsa `memory_usage` estimators.
pub(crate) fn vec_bytes<T>(len: usize) -> usize {
    len * std::mem::size_of::<T>()
}

/// Approximate live bytes of an `FxHashMap`/hashbrown table with `len` entries of
/// `(K, V)`: one control byte plus the `(K, V)` slot per bucket, bucket count grown
/// to the next power of two above `len / (7/8)`.
pub(crate) fn map_table_bytes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let cap = (len * 8 / 7 + 1).checked_next_power_of_two().unwrap_or(len);
    cap.saturating_mul(std::mem::size_of::<K>() + std::mem::size_of::<V>() + 1)
}

/// `Имя = Имя` or `Имя = <literal>`: the only assignments that provably cannot raise.
/// Deliberately conservative - when in doubt the statement CAN raise. The target must be a
/// bare variable (an index or property write can fail on the receiver). The value must be a
/// bare name read, a literal, or a minus on a number literal; a call, `Новый`, a ternary, a
/// property access or an index can raise, and so can arithmetic: `A + B` raises on a type
/// mismatch and `A / B` on a zero divisor, so it is NOT safe. A minus on a name is not safe
/// either - it raises when the name holds a string.
pub fn is_non_raising_assignment(body: &Body, stmt: StmtIdx) -> bool {
    let Stmt::Assign { target, value } = body.stmt_idx(stmt) else { return false };
    if !matches!(body.expr_idx(*target), Expr::Path(_)) {
        return false;
    }
    match body.expr_idx(*value) {
        Expr::Path(_) | Expr::Literal(_) => true,
        Expr::UnaryOp { expr, op: UnaryOp::Neg } => {
            matches!(body.expr_idx(*expr), Expr::Literal(Literal::Number(_)))
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

pub trait Lattice: Clone + PartialEq + Eq {
    fn join(&self, other: &Self) -> Self;

    fn join_in_place(&mut self, other: &Self) {
        *self = self.join(other);
    }

    /// Monotone widening applied at loop headers when inflationary join activates.
    /// Defaults to [`Lattice::join_in_place`].
    fn widen_in_place(&mut self, old: &Self) {
        self.join_in_place(old);
    }

    fn is_more_informative_than(&self, other: &Self) -> bool {
        self == other
    }

    /// Work proportional to this state's size for a clone, join or equality
    /// comparison. The default is one unit; a lattice whose states own large
    /// sets overrides it so a metered solve charges their real weight.
    fn work_weight(&self) -> usize {
        1
    }
}

/// Spends at least one unit for a state operation, so an empty state still
/// reaches the caller's cancellation check.
fn spend_for_state<L: Lattice>(spend: &mut dyn FnMut(usize) -> bool, state: &L) -> bool {
    spend(state.work_weight().max(1))
}

pub trait Transfer<L: Lattice> {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &L, body: &Body) -> L;

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut L, body: &Body) {
        *state = self.transfer_stmt(stmt_id, state, body);
    }

    fn transfer_expr(&self, _expr_id: hir_def::ExprId, state: &L, _body: &Body) -> L {
        state.clone()
    }

    fn transfer_expr_in_place(&self, expr_id: hir_def::ExprId, state: &mut L, body: &Body) {
        *state = self.transfer_expr(expr_id, state, body);
    }

    fn transfer_edge(&self, _edge_kind: CfgEdgeType, state: &L) -> L {
        state.clone()
    }

    /// Refine an outgoing preprocessor edge when the analysis knows which
    /// environments can compile it. By default both alternatives remain live.
    fn transfer_preproc_edge(&self, _condition: hir_def::LocalRange, _taken: bool, _state: &mut L) {
    }

    fn transfer_loop_var_bind(&self, _loop_var: hir_def::BindingId, _state: &mut L, _body: &Body) {}

    /// Transfer along the edge a `Для Каждого` header takes into the loop body, applied after
    /// [`Transfer::transfer_edge`]. The header binds its variable only when the collection has
    /// a further element, and its out-state is shared with the exit, where nothing was bound:
    /// an analysis that tells the two apart binds here instead of in
    /// [`Transfer::transfer_loop_var_bind`]. A `Для` header binds its counter before it tests
    /// the bound, so both of its edges leave with the variable bound and need no such hook.
    fn transfer_loop_element_edge(
        &self,
        _loop_var: hir_def::BindingId,
        _state: &mut L,
        _body: &Body,
    ) {
    }

    /// Whether states cross the `Exception` edges that only say a protected point
    /// may fail ([`ControlFlowGraph::is_possible_failure`]). An analysis that does
    /// not model such failures sees a handler entered from the entry of `Попытка`
    /// and from `ВызватьИсключение` only.
    fn follows_possible_failures(&self) -> bool {
        false
    }

    /// Transfer through the `Попытка` vertex. In a forward analysis the state
    /// computed here flows both into the protected statements and along the
    /// exception edge into the handler; a backward analysis receives the join
    /// of both successors instead and flows the result to the predecessor.
    fn transfer_try_entry(&self, _try_stmt: hir_def::StmtId, _state: &mut L, _body: &Body) {}

    /// Transfer along the `Exception` edge that leaves the `Попытка` vertex, applied after
    /// [`Transfer::transfer_edge`]. The vertex precedes every protected statement, so its
    /// out-state knows nothing of what they do. What is added here reaches the handler and
    /// not the protected body: the vertex has one out-state shared by both successors.
    ///
    /// Only the edge leaving a `CfgVertex::Try` is offered, not the `Exception` edge of
    /// `ВызватьИсключение`. Analyses that follow possible-failure edges already see each
    /// protected point; this hook is for an analysis that does not, and still needs what the
    /// protected prefix has certainly done by the time the handler runs.
    fn transfer_exception_edge(&self, _try_stmt: hir_def::StmtId, _state: &mut L, _body: &Body) {}

    /// Transfer through a `#Если` / `#ИначеЕсли` preprocessor condition vertex.
    fn transfer_preproc_condition(
        &self,
        _cond: &cfg::PreprocConditionVertex,
        _state: &mut L,
        _body: &Body,
    ) {
    }

    /// Joins an incoming predecessor state into the accumulated entry state of `block`.
    /// Defaults to [`Lattice::join_in_place`]; analyses that compact states using block-local
    /// information (such as backward liveness) can override it.
    fn join_at_block(&self, _block: NodeIndex, target: &mut L, incoming: &L) {
        target.join_in_place(incoming);
    }
}

pub struct DataflowSolver<L: Lattice, T: Transfer<L>> {
    cfg: Arc<ControlFlowGraph>,

    body: Body,

    transfer: T,

    block_in: FxHashMap<NodeIndex, L>,

    block_out: FxHashMap<NodeIndex, L>,

    max_iterations: usize,

    direction: Direction,

    /// Join freshly merged predecessor states with the block's prior `block_in` so a transfer
    /// with intentional non-monotone no-op arms ascends monotonically to a sound post-fixpoint
    /// instead of oscillating. For monotone transfers this is a no-op (`old_in ⊑ new_in`).
    inflationary_join: bool,

    /// Optional per-loop-header visit count after which [`Lattice::widen_in_place`] activates
    /// on that header, avoiding wasted iterations on oscillating loops.
    header_widening_threshold: Option<usize>,
}

impl<L: Lattice, T: Transfer<L>> DataflowSolver<L, T> {
    pub fn new(cfg: Arc<ControlFlowGraph>, body: Body, transfer: T) -> Self {
        Self {
            cfg,
            body,
            transfer,
            block_in: FxHashMap::default(),
            block_out: FxHashMap::default(),
            max_iterations: DEFAULT_MAX_ITERATIONS,
            direction: Direction::Forward,
            inflationary_join: false,
            header_widening_threshold: None,
        }
    }

    pub fn set_direction(&mut self, direction: Direction) {
        self.direction = direction;
    }

    pub fn set_max_iterations(&mut self, max_iterations: usize) {
        self.max_iterations = max_iterations;
    }

    pub fn set_inflationary_join(&mut self, enabled: bool) {
        self.inflationary_join = enabled;
    }

    /// Enables widening at loop headers (`widening_nodes`) as soon as a header has been visited
    /// more than `threshold` times.
    pub fn set_header_widening_threshold(&mut self, threshold: usize) {
        self.inflationary_join = true;
        self.header_widening_threshold = Some(threshold);
    }

    pub fn set_initial_state(&mut self, initial: L) {
        if let Some(entry) = self.cfg.start() {
            self.block_in.insert(entry, initial);
        }
    }

    pub fn set_initial_state_at_exit(&mut self, initial: L) {
        let exit = self.cfg.exit();
        debug_assert!(
            self.cfg
                .vertices()
                .all(|(idx, _)| self.block_in.contains_key(&idx)
                    && self.block_out.contains_key(&idx)),
            "set_initial_state_at_exit must be called *after* set_bottom_factory \
             (or another initialiser that seeds block_in/block_out for every vertex) — \
             otherwise the factory called later will overwrite the seeded exit OUT state",
        );
        self.block_out.insert(exit, initial);
    }

    pub fn set_bottom_factory<F>(&mut self, factory: F)
    where
        F: Fn() -> L,
    {
        for (block_idx, _vertex) in self.cfg.vertices() {
            self.block_in.insert(block_idx, factory());
            self.block_out.insert(block_idx, factory());
        }
    }

    /// [`DataflowSolver::set_bottom_factory`] that meters every bottom state
    /// before the factory builds it: each of a vertex's two states charges
    /// `cost_per_state` through `spend`, and a refusal stops the seeding with
    /// `false`, leaving the solver uninitialized — the caller must give up
    /// instead of solving. Like [`spend_for_state`], a state charges at least
    /// one unit, so even a free state still reaches the cancellation check.
    pub fn set_bottom_factory_with_work<F>(
        &mut self,
        mut factory: F,
        cost_per_state: usize,
        spend: &mut dyn FnMut(usize) -> bool,
    ) -> bool
    where
        F: FnMut() -> L,
    {
        for (block_idx, _vertex) in self.cfg.vertices() {
            if !spend(cost_per_state.max(1)) {
                return false;
            }
            self.block_in.insert(block_idx, factory());
            if !spend(cost_per_state.max(1)) {
                return false;
            }
            self.block_out.insert(block_idx, factory());
        }
        true
    }

    pub fn solve(self) -> Option<DataflowResult<L>> {
        self.solve_with_work(&mut |_| true)
    }

    /// [`DataflowSolver::solve`] that reports its work to `spend` and stops with a
    /// non-converged result as soon as `spend` refuses more work. A block visit, each
    /// traversed incoming or outgoing edge, and every state clone, transfer and join
    /// spend in proportion to [`Lattice::work_weight`], so repeated visits of a block
    /// and merges of large states are metered on every round.
    pub fn solve_with_work(
        self,
        spend: &mut dyn FnMut(usize) -> bool,
    ) -> Option<DataflowResult<L>> {
        match self.direction {
            Direction::Forward => self.solve_forward(spend),
            Direction::Backward => self.solve_backward(spend),
        }
    }

    fn solve_forward(mut self, spend: &mut dyn FnMut(usize) -> bool) -> Option<DataflowResult<L>> {
        use std::collections::VecDeque;

        let entry = self.cfg.start();
        assert!(
            self.cfg
                .vertices()
                .all(|(idx, _)| self.block_in.contains_key(&idx)
                    && self.block_out.contains_key(&idx)),
            "All blocks must be initialized before solve(). Call set_bottom_factory() first."
        );

        let rpo = self.cfg.reverse_postorder();
        let widening_nodes: FxHashSet<NodeIndex> = if self.inflationary_join {
            let rpo_pos: FxHashMap<NodeIndex, usize> =
                rpo.iter().enumerate().map(|(pos, &node)| (node, pos)).collect();
            let mut set = FxHashSet::default();
            for &node in &rpo {
                let Some(&node_pos) = rpo_pos.get(&node) else { continue };
                let has_retreating = self.cfg.incoming_edges(node).any(|(pred, edge_kind)| {
                    self.crosses(pred, *edge_kind)
                        && rpo_pos.get(&pred).is_some_and(|&pred_pos| node_pos <= pred_pos)
                });
                if has_retreating {
                    set.insert(node);
                }
            }
            set
        } else {
            FxHashSet::default()
        };
        let mut worklist: VecDeque<NodeIndex> = rpo.into_iter().collect();

        let mut worklist_set: FxHashSet<NodeIndex> = worklist.iter().copied().collect();

        let mut iterations = 0;
        let mut widening_active = false;
        let mut widening_iterations = 0;
        let mut header_visits: FxHashMap<NodeIndex, usize> = FxHashMap::default();
        let mut converged = true;

        'solve: while let Some(block_idx) = worklist.pop_front() {
            worklist_set.remove(&block_idx);
            iterations += 1;

            if !spend(1) {
                tracing::debug!("Forward dataflow analysis stopped by its work budget");
                converged = false;
                break;
            }

            if iterations > self.max_iterations {
                if self.inflationary_join {
                    widening_active = true;
                    widening_iterations += 1;
                    if widening_iterations > self.max_iterations {
                        tracing::warn!(
                            "Dataflow analysis exceeded max widening iterations ({}), returning partial solution",
                            self.max_iterations
                        );
                        converged = false;
                        break;
                    }
                } else {
                    tracing::warn!(
                        "Dataflow analysis exceeded max iterations ({}), returning partial solution",
                        self.max_iterations
                    );
                    converged = false;
                    break;
                }
            }

            let has_predecessors = self.cfg.incoming_edges(block_idx).next().is_some();
            let is_entry = Some(block_idx) == entry;

            let mut in_state = if is_entry && !has_predecessors {
                let stored = self.block_in.get(&block_idx).expect("block_in should be initialized");
                if !spend_for_state(spend, stored) {
                    converged = false;
                    break 'solve;
                }
                stored.clone()
            } else {
                let mut state: Option<L> = None;
                for (pred_idx, edge_kind) in self.cfg.incoming_edges(block_idx) {
                    if !spend(1) {
                        converged = false;
                        break 'solve;
                    }
                    if !self.crosses(pred_idx, *edge_kind) {
                        continue;
                    }
                    if let Some(pred_out) = self.block_out.get(&pred_idx) {
                        let Some(edge_state) =
                            self.transfer_edge_state(pred_idx, *edge_kind, pred_out, spend)
                        else {
                            converged = false;
                            break 'solve;
                        };
                        match &mut state {
                            None => {
                                state = Some(edge_state);
                            }
                            Some(s) => {
                                if !spend_for_state(spend, s)
                                    || !spend_for_state(spend, &edge_state)
                                {
                                    converged = false;
                                    break 'solve;
                                }
                                self.transfer.join_at_block(block_idx, s, &edge_state);
                            }
                        }
                    }
                }
                match state {
                    Some(state) => state,
                    None => {
                        let stored =
                            self.block_in.get(&block_idx).expect("block_in should be initialized");
                        if !spend_for_state(spend, stored) {
                            converged = false;
                            break 'solve;
                        }
                        stored.clone()
                    }
                }
            };

            let widen_here = if widening_nodes.contains(&block_idx) {
                let visits = header_visits.entry(block_idx).or_insert(0);
                *visits += 1;
                widening_active
                    || self.header_widening_threshold.is_some_and(|threshold| *visits > threshold)
            } else {
                false
            };
            if widen_here {
                if let Some(old_in) = self.block_in.get(&block_idx) {
                    if !spend_for_state(spend, old_in) || !spend_for_state(spend, &in_state) {
                        converged = false;
                        break;
                    }
                    in_state.widen_in_place(old_in);
                }
            }

            if !spend_for_state(spend, &in_state) {
                converged = false;
                break;
            }
            self.block_in.insert(block_idx, in_state.clone());

            let Some(out_state) = self.transfer_block(block_idx, &in_state, spend) else {
                converged = false;
                break;
            };

            let changed = if let Some(old_out) = self.block_out.get(&block_idx) {
                if !spend_for_state(spend, &out_state) || !spend_for_state(spend, old_out) {
                    converged = false;
                    break;
                }
                &out_state != old_out
            } else {
                true
            };

            if changed {
                if !spend_for_state(spend, &out_state) {
                    converged = false;
                    break;
                }
                self.block_out.insert(block_idx, out_state);

                for (succ_idx, _edge) in self.cfg.outgoing_edges(block_idx) {
                    if !spend(1) {
                        converged = false;
                        break 'solve;
                    }
                    if worklist_set.insert(succ_idx) {
                        worklist.push_back(succ_idx);
                    }
                }
            }
        }

        tracing::debug!("Forward dataflow analysis converged in {} iterations", iterations);

        Some(DataflowResult {
            block_in: self.block_in,
            block_out: self.block_out,
            cfg: self.cfg,
            converged,
        })
    }

    fn solve_backward(mut self, spend: &mut dyn FnMut(usize) -> bool) -> Option<DataflowResult<L>> {
        use std::collections::VecDeque;

        let exit = self.cfg.exit();
        let num_blocks = self.cfg.vertices().count();

        assert!(
            self.cfg
                .vertices()
                .all(|(idx, _)| self.block_in.contains_key(&idx)
                    && self.block_out.contains_key(&idx)),
            "All blocks must be initialized before solve(). Call set_bottom_factory() first."
        );

        let postorder = self.cfg.postorder_from_exit();
        let mut worklist: VecDeque<NodeIndex> = postorder.into_iter().collect();

        let mut worklist_set: FxHashSet<NodeIndex> = worklist.iter().copied().collect();

        let mut iterations = 0;
        let mut converged = true;
        let mut block_visit_count: rustc_hash::FxHashMap<NodeIndex, usize> =
            rustc_hash::FxHashMap::default();

        'solve: while let Some(block_idx) = worklist.pop_front() {
            worklist_set.remove(&block_idx);
            iterations += 1;
            *block_visit_count.entry(block_idx).or_insert(0) += 1;

            if !spend(1) {
                tracing::debug!("Backward dataflow analysis stopped by its work budget");
                converged = false;
                break;
            }

            if iterations > self.max_iterations {
                let max_visits = block_visit_count.values().max().copied().unwrap_or(0);
                let avg_visits = iterations as f64 / num_blocks as f64;

                tracing::debug!(
                    "Backward dataflow analysis exceeded max iterations: {} iterations, {} blocks, max visits per block: {}, avg visits: {:.1}",
                    iterations,
                    num_blocks,
                    max_visits,
                    avg_visits
                );

                let mut frequent_blocks: Vec<_> = block_visit_count.iter().collect();
                frequent_blocks.sort_by_key(|(_, &count)| std::cmp::Reverse(count));

                if !frequent_blocks.is_empty() {
                    tracing::debug!("Top 5 most visited blocks:");
                    for (idx, count) in frequent_blocks.iter().take(5) {
                        tracing::debug!("  Block {:?}: {} visits", idx, count);
                    }
                }

                converged = false;
                break;
            }

            let has_successors = self.cfg.outgoing_edges(block_idx).next().is_some();
            let is_exit = block_idx == exit;

            let out_state = if is_exit && !has_successors {
                let stored =
                    self.block_out.get(&block_idx).expect("block_out should be initialized");
                if !spend_for_state(spend, stored) {
                    converged = false;
                    break 'solve;
                }
                stored.clone()
            } else {
                let mut state: Option<L> = None;
                for (succ_idx, edge_kind) in self.cfg.outgoing_edges(block_idx) {
                    if !spend(1) {
                        converged = false;
                        break 'solve;
                    }
                    if !self.crosses(block_idx, *edge_kind) {
                        continue;
                    }
                    if let Some(succ_in) = self.block_in.get(&succ_idx) {
                        let Some(edge_state) =
                            self.transfer_edge_state(block_idx, *edge_kind, succ_in, spend)
                        else {
                            converged = false;
                            break 'solve;
                        };
                        match &mut state {
                            None => {
                                state = Some(edge_state);
                            }
                            Some(s) => {
                                if !spend_for_state(spend, s)
                                    || !spend_for_state(spend, &edge_state)
                                {
                                    converged = false;
                                    break 'solve;
                                }
                                self.transfer.join_at_block(block_idx, s, &edge_state);
                            }
                        }
                    }
                }
                match state {
                    Some(state) => state,
                    None => {
                        let stored = self
                            .block_out
                            .get(&block_idx)
                            .expect("block_out should be initialized");
                        if !spend_for_state(spend, stored) {
                            converged = false;
                            break 'solve;
                        }
                        stored.clone()
                    }
                }
            };

            if !spend_for_state(spend, &out_state) {
                converged = false;
                break;
            }
            self.block_out.insert(block_idx, out_state.clone());

            let Some(in_state) = self.transfer_block(block_idx, &out_state, spend) else {
                converged = false;
                break;
            };

            let changed = if let Some(old_in) = self.block_in.get(&block_idx) {
                if !spend_for_state(spend, &in_state) || !spend_for_state(spend, old_in) {
                    converged = false;
                    break;
                }
                &in_state != old_in
            } else {
                true
            };

            if changed {
                if !spend_for_state(spend, &in_state) {
                    converged = false;
                    break;
                }
                self.block_in.insert(block_idx, in_state);

                for (pred_idx, _edge) in self.cfg.incoming_edges(block_idx) {
                    if !spend(1) {
                        converged = false;
                        break 'solve;
                    }
                    if worklist_set.insert(pred_idx) {
                        worklist.push_back(pred_idx);
                    }
                }
            }
        }

        let max_visits = block_visit_count.values().max().copied().unwrap_or(0);
        let avg_visits = if num_blocks > 0 { iterations as f64 / num_blocks as f64 } else { 0.0 };

        if iterations > 100 {
            tracing::info!(
                "Backward dataflow analysis converged: {} iterations, {} blocks, max visits: {}, avg visits: {:.1}",
                iterations,
                num_blocks,
                max_visits,
                avg_visits
            );
        } else {
            tracing::debug!(
                "Backward dataflow analysis converged: {} iterations, {} blocks",
                iterations,
                num_blocks
            );
        }

        Some(DataflowResult {
            block_in: self.block_in,
            block_out: self.block_out,
            cfg: self.cfg,
            converged,
        })
    }

    fn crosses(&self, from: NodeIndex, kind: CfgEdgeType) -> bool {
        self.transfer.follows_possible_failures() || !self.cfg.is_possible_failure(from, kind)
    }

    /// [`Transfer::transfer_edge`], plus [`Transfer::transfer_exception_edge`] on the
    /// `Exception` edge of a `Попытка` and [`Transfer::transfer_loop_element_edge`] on the
    /// edge from a `Для Каждого` header into its body. The edge state is a clone of `state`, so its
    /// work is charged before the clone.
    fn transfer_edge_state(
        &self,
        source: NodeIndex,
        edge_kind: CfgEdgeType,
        state: &L,
        spend: &mut dyn FnMut(usize) -> bool,
    ) -> Option<L> {
        if !spend_for_state(spend, state) {
            return None;
        }
        let mut edge_state = self.transfer.transfer_edge(edge_kind, state);
        if matches!(edge_kind, CfgEdgeType::TrueBranch | CfgEdgeType::FalseBranch) {
            if let Some(cfg::CfgVertex::PreprocCondition(condition)) = self.cfg.vertex(source) {
                self.transfer.transfer_preproc_edge(
                    condition.condition_range,
                    edge_kind == CfgEdgeType::TrueBranch,
                    &mut edge_state,
                );
            }
        }
        if edge_kind == CfgEdgeType::TrueBranch {
            if let Some(cfg::CfgVertex::ForEachHeader(header)) = self.cfg.vertex(source) {
                self.transfer.transfer_loop_element_edge(
                    header.loop_var,
                    &mut edge_state,
                    &self.body,
                );
            }
        }
        if matches!(edge_kind, CfgEdgeType::Exception)
            && matches!(self.cfg.vertex(source), Some(cfg::CfgVertex::Try))
        {
            if let Some(try_stmt) = self.cfg.source_stmt_id(source) {
                if !spend(1) {
                    return None;
                }
                self.transfer.transfer_exception_edge(try_stmt, &mut edge_state, &self.body);
            }
        }
        Some(edge_state)
    }

    fn transfer_block(
        &self,
        block_idx: NodeIndex,
        in_state: &L,
        spend: &mut dyn FnMut(usize) -> bool,
    ) -> Option<L> {
        use cfg::CfgVertex;

        let Some(vertex) = self.cfg.vertex(block_idx) else {
            return spend_for_state(spend, in_state).then(|| in_state.clone());
        };

        if !spend_for_state(spend, in_state) {
            return None;
        }
        match vertex {
            CfgVertex::BasicBlock(block) => {
                let mut state = in_state.clone();
                for &stmt_id in block.statements() {
                    if !spend_for_state(spend, &state) {
                        return None;
                    }
                    self.transfer.transfer_stmt_in_place(
                        stmt_id.into_raw(),
                        &mut state,
                        &self.body,
                    );
                }
                Some(state)
            }

            CfgVertex::WhileHeader(while_vertex) => {
                let mut state = in_state.clone();
                if !spend_for_state(spend, &state) {
                    return None;
                }
                self.transfer.transfer_expr_in_place(
                    while_vertex.condition,
                    &mut state,
                    &self.body,
                );
                Some(state)
            }

            CfgVertex::Conditional(conditional_vertex) => {
                let mut state = in_state.clone();
                if !spend_for_state(spend, &state) {
                    return None;
                }
                self.transfer.transfer_expr_in_place(
                    conditional_vertex.condition,
                    &mut state,
                    &self.body,
                );
                Some(state)
            }

            CfgVertex::LoopEntry(entry) => {
                let mut state = in_state.clone();
                for &root in entry.roots() {
                    if !spend_for_state(spend, &state) {
                        return None;
                    }
                    self.transfer.transfer_expr_in_place(root, &mut state, &self.body);
                }
                Some(state)
            }

            CfgVertex::ForHeader(for_vertex) => {
                let mut state = in_state.clone();
                if !spend_for_state(spend, &state) {
                    return None;
                }
                self.transfer.transfer_loop_var_bind(for_vertex.loop_var, &mut state, &self.body);
                Some(state)
            }

            CfgVertex::ForEachHeader(foreach_vertex) => {
                let mut state = in_state.clone();
                if !spend_for_state(spend, &state) {
                    return None;
                }
                self.transfer.transfer_loop_var_bind(
                    foreach_vertex.loop_var,
                    &mut state,
                    &self.body,
                );
                Some(state)
            }

            CfgVertex::Try => {
                let mut state = in_state.clone();
                if let Some(try_stmt) = self.cfg.source_stmt_id(block_idx) {
                    if !spend_for_state(spend, &state) {
                        return None;
                    }
                    self.transfer.transfer_try_entry(try_stmt, &mut state, &self.body);
                }
                Some(state)
            }

            CfgVertex::PreprocCondition(cond) => {
                let mut state = in_state.clone();
                if !spend_for_state(spend, &state) {
                    return None;
                }
                self.transfer.transfer_preproc_condition(cond, &mut state, &self.body);
                Some(state)
            }

            _ => Some(in_state.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataflowResult<L: Lattice> {
    block_in: FxHashMap<NodeIndex, L>,

    block_out: FxHashMap<NodeIndex, L>,

    cfg: Arc<ControlFlowGraph>,

    converged: bool,
}

impl<L: Lattice> DataflowResult<L> {
    pub fn block_in(&self, block: NodeIndex) -> Option<&L> {
        self.block_in.get(&block)
    }

    pub fn block_out(&self, block: NodeIndex) -> Option<&L> {
        self.block_out.get(&block)
    }

    pub fn cfg(&self) -> &ControlFlowGraph {
        &self.cfg
    }

    /// `false` when the iteration budget ran out and the states are a partial solution.
    pub fn converged(&self) -> bool {
        self.converged
    }

    /// Pointwise lattice join of two solutions computed over the same CFG (e.g. different
    /// conditional-compilation environment classes).
    pub fn join_with(&mut self, other: &Self) {
        self.converged &= other.converged;
        for (&node, state) in &other.block_in {
            self.block_in
                .entry(node)
                .and_modify(|existing| existing.join_in_place(state))
                .or_insert_with(|| state.clone());
        }
        for (&node, state) in &other.block_out {
            self.block_out
                .entry(node)
                .and_modify(|existing| existing.join_in_place(state))
                .or_insert_with(|| state.clone());
        }
    }

    pub fn blocks(&self) -> impl Iterator<Item = (NodeIndex, &L, &L)> {
        self.block_in.iter().filter_map(move |(idx, in_state)| {
            self.block_out.get(idx).map(|out_state| (*idx, in_state, out_state))
        })
    }

    /// Approximate live heap bytes for Salsa's `memory_usage` report: the two
    /// per-block lattice maps (`block_in`/`block_out`). `value_heap` supplies the
    /// heap owned by each lattice value (e.g. a bitset's words) — the generic `L`
    /// cannot report it here. The shared `Arc<ControlFlowGraph>` is counted as the
    /// pointer only (its payload is owned by the CFG memo), so it is omitted; the
    /// HIR `Body` is not retained here (callers re-source it from the body memo).
    pub fn estimated_heap_with(&self, value_heap: impl Fn(&L) -> usize) -> usize {
        let mut bytes = map_table_bytes::<NodeIndex, L>(self.block_in.len());
        for v in self.block_in.values() {
            bytes += value_heap(v);
        }
        bytes += map_table_bytes::<NodeIndex, L>(self.block_out.len());
        for v in self.block_out.values() {
            bytes += value_heap(v);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct IntSetLattice {
        values: Vec<i32>,
    }

    impl Lattice for IntSetLattice {
        fn join(&self, other: &Self) -> Self {
            let mut values = self.values.clone();
            for &v in &other.values {
                if !values.contains(&v) {
                    values.push(v);
                }
            }
            values.sort_unstable();
            Self { values }
        }
    }

    #[test]
    fn test_lattice_bottom() {
        let bottom = IntSetLattice { values: vec![] };
        assert!(bottom.values.is_empty());
    }

    #[test]
    fn test_lattice_join() {
        let a = IntSetLattice { values: vec![1, 2, 3] };
        let b = IntSetLattice { values: vec![2, 3, 4] };
        let joined = a.join(&b);
        assert_eq!(joined.values, vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_lattice_join_idempotent() {
        let a = IntSetLattice { values: vec![1, 2, 3] };
        let joined = a.join(&a);
        assert_eq!(joined, a);
    }

    #[test]
    fn test_lattice_join_commutative() {
        let a = IntSetLattice { values: vec![1, 2] };
        let b = IntSetLattice { values: vec![3, 4] };
        assert_eq!(a.join(&b), b.join(&a));
    }

    #[test]
    fn test_lattice_bottom_identity() {
        let a = IntSetLattice { values: vec![1, 2, 3] };
        let bottom = IntSetLattice { values: vec![] };
        assert_eq!(bottom.join(&a), a);
        assert_eq!(a.join(&bottom), a);
    }

    struct NoopTransfer;

    impl Transfer<IntSetLattice> for NoopTransfer {
        fn transfer_stmt(&self, _: RawIdx, state: &IntSetLattice, _: &Body) -> IntSetLattice {
            state.clone()
        }
    }

    #[test]
    fn transfer_edge_default_is_identity_across_all_edge_kinds() {
        let s = IntSetLattice { values: vec![1, 2, 3] };
        let t = NoopTransfer;
        for edge in [
            CfgEdgeType::Unconditional,
            CfgEdgeType::TrueBranch,
            CfgEdgeType::FalseBranch,
            CfgEdgeType::Exception,
            CfgEdgeType::Unexecutable,
        ] {
            assert_eq!(t.transfer_edge(edge, &s), s, "edge {edge:?}");
        }
    }

    struct SignSplitTransfer;

    impl Transfer<IntSetLattice> for SignSplitTransfer {
        fn transfer_stmt(&self, _: RawIdx, state: &IntSetLattice, _: &Body) -> IntSetLattice {
            state.clone()
        }
        fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &IntSetLattice) -> IntSetLattice {
            match edge_kind {
                CfgEdgeType::TrueBranch => IntSetLattice {
                    values: state.values.iter().copied().filter(|v| *v > 0).collect(),
                },
                CfgEdgeType::FalseBranch => IntSetLattice {
                    values: state.values.iter().copied().filter(|v| *v <= 0).collect(),
                },
                _ => state.clone(),
            }
        }
    }

    /// Adds the number of every statement it passes.
    struct RecordingTransfer {
        follows_possible_failures: bool,
    }

    impl Transfer<IntSetLattice> for RecordingTransfer {
        fn transfer_stmt(&self, stmt: RawIdx, state: &IntSetLattice, _: &Body) -> IntSetLattice {
            let mut values = state.values.clone();
            values.push(u32::from(stmt) as i32);
            IntSetLattice { values }
        }

        fn follows_possible_failures(&self) -> bool {
            self.follows_possible_failures
        }
    }

    /// `[s0]` → `Попытка` → `[s1]` → exit, with the protected `[s1]` and the entry of
    /// `Попытка` both leaving for the handler: only an analysis following possible
    /// failures sees in the handler what `[s1]` did.
    #[test]
    fn possible_failure_edges_are_crossed_only_on_request() {
        use cfg::{BasicBlockVertex, CfgVertex, ControlFlowGraph};
        use hir_def::StmtId;

        let block = |stmt: u32| {
            let mut block = BasicBlockVertex::new();
            block.add_statement(StmtId::from_raw(RawIdx::from(stmt)));
            CfgVertex::BasicBlock(block)
        };
        let mut cfg = ControlFlowGraph::new();
        let start = cfg.add_vertex(block(0));
        let try_vertex = cfg.add_vertex(CfgVertex::Try);
        let point = cfg.add_vertex(block(1));
        let handler = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let exit = cfg.exit();
        cfg.set_start(start);
        cfg.add_edge(start, try_vertex, CfgEdgeType::Unconditional);
        cfg.add_edge(try_vertex, point, CfgEdgeType::Unconditional);
        cfg.add_edge(try_vertex, handler, CfgEdgeType::Exception);
        cfg.add_edge(point, exit, CfgEdgeType::Unconditional);
        cfg.add_edge(point, handler, CfgEdgeType::Exception);
        cfg.add_edge(handler, exit, CfgEdgeType::Unconditional);
        assert!(cfg.is_possible_failure(point, CfgEdgeType::Exception));
        assert!(!cfg.is_possible_failure(try_vertex, CfgEdgeType::Exception));
        let cfg = Arc::new(cfg);

        let handler_in = |follows_possible_failures| {
            let transfer = RecordingTransfer { follows_possible_failures };
            let mut solver = DataflowSolver::new(cfg.clone(), Body::default(), transfer);
            solver.set_bottom_factory(|| IntSetLattice { values: vec![] });
            solver.set_initial_state(IntSetLattice { values: vec![] });
            let mut values = solver.solve().unwrap().block_in(handler).unwrap().values.clone();
            values.sort_unstable();
            values
        };
        assert_eq!(handler_in(false), vec![0]);
        assert_eq!(handler_in(true), vec![0, 1]);
    }

    #[test]
    fn transfer_edge_override_refines_per_branch() {
        let s = IntSetLattice { values: vec![-2, -1, 0, 1, 2] };
        let t = SignSplitTransfer;
        assert_eq!(t.transfer_edge(CfgEdgeType::TrueBranch, &s).values, vec![1, 2]);
        assert_eq!(t.transfer_edge(CfgEdgeType::FalseBranch, &s).values, vec![-2, -1, 0]);
        assert_eq!(t.transfer_edge(CfgEdgeType::Unconditional, &s), s);
        assert_eq!(t.transfer_edge(CfgEdgeType::Exception, &s), s);
        assert_eq!(t.transfer_edge(CfgEdgeType::Unexecutable, &s), s);
    }

    #[test]
    fn solve_forward_applies_transfer_edge_at_branch_successors() {
        use cfg::{BasicBlockVertex, CfgVertex, ControlFlowGraph};

        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let cond = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let tside = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let fside = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let merge = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let exit = cfg.exit();
        cfg.set_start(entry);
        cfg.add_edge(entry, cond, CfgEdgeType::Unconditional);
        cfg.add_edge(cond, tside, CfgEdgeType::TrueBranch);
        cfg.add_edge(cond, fside, CfgEdgeType::FalseBranch);
        cfg.add_edge(tside, merge, CfgEdgeType::Unconditional);
        cfg.add_edge(fside, merge, CfgEdgeType::Unconditional);
        cfg.add_edge(merge, exit, CfgEdgeType::Unconditional);

        let body = Body::default();
        let initial = IntSetLattice { values: vec![-2, -1, 0, 1, 2] };

        let mut solver = DataflowSolver::new(Arc::new(cfg), body, SignSplitTransfer);
        let bottom = IntSetLattice { values: vec![] };
        solver.set_bottom_factory(move || bottom.clone());
        solver.set_initial_state(initial.clone());
        let result = solver.solve().expect("forward solve converges");

        let tside_in = result.block_in(tside).expect("tside IN exists");
        assert_eq!(tside_in.values, vec![1, 2], "TrueBranch edge did not refine state");

        let fside_in = result.block_in(fside).expect("fside IN exists");
        assert_eq!(fside_in.values, vec![-2, -1, 0], "FalseBranch edge did not refine state");

        let merge_in = result.block_in(merge).expect("merge IN exists");
        let mut merged: Vec<i32> = merge_in.values.clone();
        merged.sort_unstable();
        assert_eq!(merged, vec![-2, -1, 0, 1, 2], "diamond merge must recover full set");
    }

    /// Counts every `Clone::clone` of itself and reports its length as work, so a
    /// test can see whether a clone happened behind a charge the budget refused.
    #[derive(Debug, PartialEq, Eq)]
    struct CloneCountedLattice {
        values: Vec<usize>,
        clones: Rc<Cell<usize>>,
    }

    impl Clone for CloneCountedLattice {
        fn clone(&self) -> Self {
            self.clones.set(self.clones.get() + 1);
            Self { values: self.values.clone(), clones: Rc::clone(&self.clones) }
        }
    }

    impl Lattice for CloneCountedLattice {
        fn join(&self, other: &Self) -> Self {
            let mut values = self.values.clone();
            for &v in &other.values {
                if !values.contains(&v) {
                    values.push(v);
                }
            }
            values.sort_unstable();
            Self { values, clones: Rc::clone(&self.clones) }
        }

        fn work_weight(&self) -> usize {
            self.values.len()
        }
    }

    struct PassThroughTransfer;

    impl Transfer<CloneCountedLattice> for PassThroughTransfer {
        fn transfer_stmt(
            &self,
            _: RawIdx,
            state: &CloneCountedLattice,
            _: &Body,
        ) -> CloneCountedLattice {
            state.clone()
        }
    }

    fn refused_after(accepted: usize) -> impl FnMut(usize) -> bool {
        let mut calls = 0;
        move |_amount| {
            calls += 1;
            calls <= accepted
        }
    }

    /// The first spend of a solve is the block visit, the second is the charge
    /// for cloning the large entry state; refusing it must leave the state
    /// uncloned instead of copying it and stopping afterwards.
    #[test]
    fn budget_refusal_does_not_clone_the_entry_state() {
        use cfg::{BasicBlockVertex, CfgVertex};

        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.set_start(entry);

        let clones = Rc::new(Cell::new(0usize));
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        solver.set_bottom_factory(|| CloneCountedLattice {
            values: Vec::new(),
            clones: Rc::clone(&clones),
        });
        solver.set_initial_state(CloneCountedLattice {
            values: vec![0; 1_000_000],
            clones: Rc::clone(&clones),
        });

        let result =
            solver.solve_with_work(&mut refused_after(1)).expect("solve returns a partial result");

        assert!(!result.converged(), "the entry-state charge must be refused");
        assert_eq!(clones.get(), 0, "a state whose charge was refused must not be cloned");
    }

    /// Mirror of the entry-state refusal for a backward solve seeded at exit.
    #[test]
    fn budget_refusal_does_not_clone_the_exit_state() {
        let cfg = ControlFlowGraph::new();

        let clones = Rc::new(Cell::new(0usize));
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        solver.set_direction(Direction::Backward);
        solver.set_bottom_factory(|| CloneCountedLattice {
            values: Vec::new(),
            clones: Rc::clone(&clones),
        });
        solver.set_initial_state_at_exit(CloneCountedLattice {
            values: vec![0; 1_000_000],
            clones: Rc::clone(&clones),
        });

        let result =
            solver.solve_with_work(&mut refused_after(1)).expect("solve returns a partial result");

        assert!(!result.converged(), "the exit-state charge must be refused");
        assert_eq!(clones.get(), 0, "a state whose charge was refused must not be cloned");
    }

    /// The entry block whose only incoming edge is an un-crossed possible-failure
    /// edge has no predecessor state and falls back to its seeded IN state; the
    /// budget refuses that fallback charge (visit, incoming edge, fallback), so
    /// the seeded state must not be cloned either.
    #[test]
    fn budget_refusal_does_not_clone_the_fallback_state() {
        use cfg::{BasicBlockVertex, CfgVertex};

        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let mid = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let exit = cfg.exit();
        cfg.set_start(entry);
        cfg.add_edge(entry, mid, CfgEdgeType::Unconditional);
        cfg.add_edge(mid, exit, CfgEdgeType::Unconditional);
        cfg.add_edge(mid, entry, CfgEdgeType::Exception);

        let clones = Rc::new(Cell::new(0usize));
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        solver.set_bottom_factory(|| CloneCountedLattice {
            values: Vec::new(),
            clones: Rc::clone(&clones),
        });

        let result =
            solver.solve_with_work(&mut refused_after(2)).expect("solve returns a partial result");

        assert!(!result.converged(), "the fallback charge must be refused");
        assert_eq!(clones.get(), 0, "the fallback state must not be cloned behind its refusal");
    }

    /// Each bottom state is charged before the factory builds it, so a budget
    /// that funds exactly `n` charges builds exactly `n` states and stops; a
    /// full budget builds both states of every vertex and the solve may run.
    #[test]
    fn bottom_factory_charges_each_state_before_it_is_built() {
        use cfg::{BasicBlockVertex, CfgEdgeType, CfgVertex};

        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let mid = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.set_start(entry);
        cfg.add_edge(entry, mid, CfgEdgeType::Unconditional);
        let vertices = cfg.vertex_count();

        let builds = Rc::new(Cell::new(0usize));
        let clones = Rc::new(Cell::new(0usize));
        let mut solver =
            DataflowSolver::new(Arc::new(cfg.clone()), Body::default(), PassThroughTransfer);
        let built = solver.set_bottom_factory_with_work(
            || {
                builds.set(builds.get() + 1);
                CloneCountedLattice { values: vec![], clones: Rc::clone(&clones) }
            },
            3,
            &mut refused_after(4),
        );
        assert!(!built, "a budget that funds fewer charges than the states must refuse");
        assert_eq!(builds.get(), 4, "every accepted charge bought its state before the refusal");

        builds.set(0);
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        let built = solver.set_bottom_factory_with_work(
            || {
                builds.set(builds.get() + 1);
                CloneCountedLattice { values: vec![], clones: Rc::clone(&clones) }
            },
            3,
            &mut |_| true,
        );
        assert!(built, "an unlimited budget seeds every block");
        assert_eq!(builds.get(), 2 * vertices, "both states of every vertex are built");
    }

    /// With an adequate budget the same forward solve converges and the charged
    /// clones do happen.
    #[test]
    fn adequate_budget_converges_forward_and_clones() {
        use cfg::{BasicBlockVertex, CfgVertex};

        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.set_start(entry);

        let clones = Rc::new(Cell::new(0usize));
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        solver.set_bottom_factory(|| CloneCountedLattice {
            values: Vec::new(),
            clones: Rc::clone(&clones),
        });
        solver
            .set_initial_state(CloneCountedLattice { values: vec![7], clones: Rc::clone(&clones) });

        let result = solver.solve_with_work(&mut |_| true).expect("the solve converges");

        assert!(result.converged());
        assert_eq!(result.block_in(entry).expect("entry IN exists").values, vec![7]);
        assert!(clones.get() > 0, "an accepted charge buys its clone");
    }

    /// With an adequate budget the same backward solve converges and the charged
    /// clones do happen.
    #[test]
    fn adequate_budget_converges_backward_and_clones() {
        let cfg = ControlFlowGraph::new();
        let exit = cfg.exit();

        let clones = Rc::new(Cell::new(0usize));
        let mut solver = DataflowSolver::new(Arc::new(cfg), Body::default(), PassThroughTransfer);
        solver.set_direction(Direction::Backward);
        solver.set_bottom_factory(|| CloneCountedLattice {
            values: Vec::new(),
            clones: Rc::clone(&clones),
        });
        solver.set_initial_state_at_exit(CloneCountedLattice {
            values: vec![7],
            clones: Rc::clone(&clones),
        });

        let result = solver.solve_with_work(&mut |_| true).expect("the solve converges");

        assert!(result.converged());
        assert_eq!(result.block_out(exit).expect("exit OUT exists").values, vec![7]);
        assert!(clones.get() > 0, "an accepted charge buys its clone");
    }
}
