//! Per-body narrowing solution storage, delta merging, and solver entrypoints.

use std::sync::Arc;
use std::time::Instant;

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use dataflow::Transfer;
use hir_def::body::Body;
use hir_def::hir::{Expr, Stmt};
use hir_def::{DefWithBodyId, ExprId, IdConversion, Name};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::db::HirDatabase;
use crate::narrow_queries::{
    shadowed_guard_callees_with_base, shadowed_pure_global_callees_with_base,
};

use super::call_rebound::call_rebound_names;
use super::expr_guards::expr_has_matching_call_before_read;
use super::expr_index::NarrowExprIndex;
use super::transfer::NarrowingTransfer;
use super::{
    fold_name, join_narrow_values, narrow_value_arms, ExprIdx, NarrowState, NarrowValue, StmtIdx,
};

/// The narrowing of one body: the per-block dataflow result together with per-variable
/// statement deltas inside basic blocks, multi-root header deltas (`Для` lower→upper bound),
/// and the call expressions that may rebind variables within a single expression tree.
///
/// Storing only per-variable change points keeps memory linear in the number of mutations
/// inside straight-line blocks (instead of quadratic full-map snapshots).
pub(crate) type BlockVarDeltas = FxHashMap<Name, Box<[(u32, NarrowValue)]>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrowSolution {
    pub(crate) result: dataflow::DataflowResult<NarrowState>,
    pub(crate) stmt_pos: FxHashMap<StmtIdx, u32>,
    pub(crate) block_deltas: FxHashMap<cfg::NodeIndex, BlockVarDeltas>,
    pub(crate) header_deltas: FxHashMap<ExprIdx, FxHashMap<Name, NarrowValue>>,
    /// Per basic block, the earliest statement index that kills a variable's `not_undefined` fact.
    pub(crate) block_not_undefined_kills: FxHashMap<cfg::NodeIndex, FxHashMap<Name, u32>>,
    /// Per non-first root of a multi-root `LoopEntry`, variables whose `not_undefined` fact was
    /// killed by an earlier root of the same loop entry.
    pub(crate) header_not_undefined_kills: FxHashMap<ExprIdx, FxHashSet<Name>>,
    pub(crate) rebound_calls: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Per call expression, direct argument-rebound names (excluding indirect module-mutating
    /// calls) used when checking `not_undefined` hazards within a single expression tree.
    pub(crate) arg_rebound_calls: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Calls that may mutate module/caller state (excludes constructors, unshadowed guard
    /// built-ins, and pure state-free platform globals).
    pub(crate) not_undefined_mutating_calls: FxHashSet<ExprIdx>,
    pub(crate) shadowed_guards: FxHashSet<Name>,
    pub(crate) by_ref_params: FxHashSet<Name>,
    pub(crate) own_module_vars: FxHashSet<Name>,
    pub(crate) call_mutable_module_vars: FxHashSet<Name>,
    pub(super) syntactic_property_outputs: bool,
    pub(crate) expr_index: NarrowExprIndex,
}

impl NarrowSolution {
    pub(super) fn new(
        transfer: &NarrowingTransfer<'_>,
        body: &Body,
        result: dataflow::DataflowResult<NarrowState>,
        arg_rebound_calls_by_expr: &FxHashMap<ExprIdx, Vec<Name>>,
        module_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
        not_undefined_mutating_calls_by_node: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
        expr_index: NarrowExprIndex,
    ) -> Self {
        let mut stmt_pos = FxHashMap::default();
        let mut block_deltas = FxHashMap::default();
        let mut header_deltas = FxHashMap::default();
        let mut block_not_undefined_kills = FxHashMap::default();
        let mut header_not_undefined_kills = FxHashMap::default();
        let mut rebound_call_sets: FxHashMap<ExprIdx, FxHashSet<Name>> = FxHashMap::default();
        let mut not_undefined_mutating_calls: FxHashSet<ExprIdx> = FxHashSet::default();
        for (node, vertex) in result.cfg().vertices() {
            let Some(block_in) = result.block_in(node) else {
                continue;
            };
            if block_in.unreachable {
                continue;
            }
            if !transfer.call_mutable_module_vars.is_empty() {
                if let Some(calls) = module_mutating_calls.get(&node) {
                    for &call in calls {
                        rebound_call_sets
                            .entry(call)
                            .or_default()
                            .extend(transfer.call_mutable_module_vars.iter().cloned());
                    }
                }
            }
            if !transfer.by_ref_params.is_empty() || !transfer.call_mutable_module_vars.is_empty() {
                if let Some(calls) = not_undefined_mutating_calls_by_node.get(&node) {
                    not_undefined_mutating_calls.extend(calls.iter().copied());
                }
            }
            match vertex {
                cfg::CfgVertex::BasicBlock(block) => {
                    let mut state = block_in.clone();
                    let mut per_var: FxHashMap<Name, Vec<(u32, NarrowValue)>> =
                        FxHashMap::default();
                    let mut kills: FxHashMap<Name, u32> = FxHashMap::default();
                    for (idx, &stmt_id) in block.statements().iter().enumerate() {
                        let pos = idx as u32;
                        stmt_pos.insert(stmt_id.to_idx(), pos);
                        if state.unreachable {
                            break;
                        }
                        transfer.apply_stmt_in_place(
                            stmt_id.to_idx(),
                            &mut state,
                            body,
                            false,
                            &mut |folded, val| {
                                per_var.entry(folded.clone()).or_default().push((pos, val.clone()));
                            },
                            &mut |folded| {
                                kills.entry(folded.clone()).or_insert(pos);
                            },
                        );
                    }
                    if !per_var.is_empty() {
                        let boxed =
                            per_var.into_iter().map(|(k, v)| (k, v.into_boxed_slice())).collect();
                        block_deltas.insert(node, boxed);
                    }
                    if !kills.is_empty() {
                        block_not_undefined_kills.insert(node, kills);
                    }
                }
                cfg::CfgVertex::LoopEntry(entry) if entry.roots().len() > 1 => {
                    let mut state = block_in.clone();
                    for (idx, &root_id) in entry.roots().iter().enumerate() {
                        if idx > 0 {
                            let mut changed = FxHashMap::default();
                            for (k, v) in &state.narrowed {
                                if block_in.narrowed.get(k) != Some(v) {
                                    changed.insert(k.clone(), v.clone());
                                }
                            }
                            if !changed.is_empty() {
                                header_deltas.insert(root_id.to_idx(), changed);
                            }
                            let killed: FxHashSet<Name> = block_in
                                .not_undefined
                                .iter()
                                .filter(|k| !state.not_undefined.contains(*k))
                                .cloned()
                                .collect();
                            if !killed.is_empty() {
                                header_not_undefined_kills.insert(root_id.to_idx(), killed);
                            }
                        }
                        transfer.transfer_expr_in_place(root_id, &mut state, body);
                    }
                }
                _ => {}
            }
        }
        for (&call, names) in arg_rebound_calls_by_expr {
            rebound_call_sets.entry(call).or_default().extend(names.iter().cloned());
        }
        let rebound_calls = rebound_call_sets
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect::<Vec<_>>().into_boxed_slice()))
            .collect();
        let arg_rebound_calls = arg_rebound_calls_by_expr
            .iter()
            .map(|(&k, v)| (k, v.clone().into_boxed_slice()))
            .collect();
        Self {
            result,
            stmt_pos,
            block_deltas,
            header_deltas,
            block_not_undefined_kills,
            header_not_undefined_kills,
            rebound_calls,
            arg_rebound_calls,
            not_undefined_mutating_calls,
            shadowed_guards: transfer.shadowed_guard_callees.clone(),
            by_ref_params: transfer.by_ref_params.clone(),
            own_module_vars: transfer
                .own_module_vars
                .iter()
                .map(|norm| Name::new(norm.as_str()))
                .collect(),
            call_mutable_module_vars: transfer.call_mutable_module_vars.iter().cloned().collect(),
            syntactic_property_outputs: transfer.syntactic_property_outputs,
            expr_index,
        }
    }

    pub(super) fn join_with(&mut self, other: Self) {
        self.stmt_pos.extend(other.stmt_pos);
        let nodes: Vec<(cfg::NodeIndex, Vec<ExprIdx>)> = self
            .result
            .cfg()
            .vertices()
            .filter_map(|(node, v)| match v {
                cfg::CfgVertex::BasicBlock(_) => Some((node, Vec::new())),
                cfg::CfgVertex::LoopEntry(entry) if entry.roots().len() > 1 => {
                    Some((node, entry.roots().iter().skip(1).map(|r| r.to_idx()).collect()))
                }
                _ => None,
            })
            .collect();
        for (node, loop_roots) in nodes {
            let a_in = self.result.block_in(node).filter(|s| !s.unreachable);
            let b_in = other.result.block_in(node).filter(|s| !s.unreachable);
            match (a_in, b_in) {
                (_, None) => {}
                (None, Some(_)) => {
                    if let Some(deltas) = other.block_deltas.get(&node) {
                        self.block_deltas.insert(node, deltas.clone());
                    }
                    if let Some(kills) = other.block_not_undefined_kills.get(&node) {
                        self.block_not_undefined_kills.insert(node, kills.clone());
                    }
                    for root in loop_roots {
                        if let Some(h) = other.header_deltas.get(&root) {
                            self.header_deltas.insert(root, h.clone());
                        }
                        if let Some(hk) = other.header_not_undefined_kills.get(&root) {
                            self.header_not_undefined_kills.insert(root, hk.clone());
                        }
                    }
                }
                (Some(a_state), Some(b_state)) => {
                    let a_map = self.block_deltas.get(&node);
                    let b_map = other.block_deltas.get(&node);
                    if a_map.is_some() || b_map.is_some() {
                        let mut vars: FxHashSet<Name> = FxHashSet::default();
                        if let Some(m) = a_map {
                            vars.extend(m.keys().cloned());
                        }
                        if let Some(m) = b_map {
                            vars.extend(m.keys().cloned());
                        }
                        let mut merged_node: BlockVarDeltas = FxHashMap::default();
                        for var in vars {
                            let a_entries =
                                a_map.and_then(|m| m.get(&var)).map(|s| &s[..]).unwrap_or(&[]);
                            let b_entries =
                                b_map.and_then(|m| m.get(&var)).map(|s| &s[..]).unwrap_or(&[]);
                            let mut positions: Vec<u32> =
                                Vec::with_capacity(a_entries.len() + b_entries.len());
                            positions.extend(a_entries.iter().map(|(p, _)| *p));
                            positions.extend(b_entries.iter().map(|(p, _)| *p));
                            positions.sort_unstable();
                            positions.dedup();
                            fn val_at<'a>(
                                entries: &'a [(u32, NarrowValue)],
                                init: Option<&'a NarrowValue>,
                                pos: u32,
                            ) -> Option<&'a NarrowValue> {
                                let idx = entries.partition_point(|(p, _)| *p <= pos);
                                if idx > 0 {
                                    Some(&entries[idx - 1].1)
                                } else {
                                    init
                                }
                            }
                            let mut out: Vec<(u32, NarrowValue)> = Vec::new();
                            let mut prev = join_narrow_values(
                                a_state.narrowed.get(&var),
                                b_state.narrowed.get(&var),
                            );
                            for pos in positions {
                                let joined = join_narrow_values(
                                    val_at(a_entries, a_state.narrowed.get(&var), pos),
                                    val_at(b_entries, b_state.narrowed.get(&var), pos),
                                );
                                if joined != prev {
                                    out.push((
                                        pos,
                                        joined
                                            .clone()
                                            .unwrap_or_else(|| NarrowValue::Opaque(Box::new([]))),
                                    ));
                                    prev = joined;
                                }
                            }
                            if !out.is_empty() {
                                merged_node.insert(var, out.into_boxed_slice());
                            }
                        }
                        if merged_node.is_empty() {
                            self.block_deltas.remove(&node);
                        } else {
                            self.block_deltas.insert(node, merged_node);
                        }
                    }
                    let a_kills = self.block_not_undefined_kills.get(&node);
                    let b_kills = other.block_not_undefined_kills.get(&node);
                    if a_kills.is_some() || b_kills.is_some() {
                        let mut merged_kills: FxHashMap<Name, u32> = FxHashMap::default();
                        if let Some(m) = a_kills {
                            for (k, &pos) in m {
                                if a_state.not_undefined.contains(k)
                                    && b_state.not_undefined.contains(k)
                                {
                                    merged_kills.insert(k.clone(), pos);
                                }
                            }
                        }
                        if let Some(m) = b_kills {
                            for (k, &pos) in m {
                                if a_state.not_undefined.contains(k)
                                    && b_state.not_undefined.contains(k)
                                {
                                    merged_kills
                                        .entry(k.clone())
                                        .and_modify(|existing| *existing = (*existing).min(pos))
                                        .or_insert(pos);
                                }
                            }
                        }
                        if merged_kills.is_empty() {
                            self.block_not_undefined_kills.remove(&node);
                        } else {
                            self.block_not_undefined_kills.insert(node, merged_kills);
                        }
                    }
                    for root in loop_roots {
                        let a_h = self.header_deltas.get(&root);
                        let b_h = other.header_deltas.get(&root);
                        if a_h.is_some() || b_h.is_some() {
                            let mut vars: FxHashSet<Name> = FxHashSet::default();
                            if let Some(m) = a_h {
                                vars.extend(m.keys().cloned());
                            }
                            if let Some(m) = b_h {
                                vars.extend(m.keys().cloned());
                            }
                            let mut merged_h: FxHashMap<Name, NarrowValue> = FxHashMap::default();
                            for var in vars {
                                let av = a_h
                                    .and_then(|m| m.get(&var))
                                    .or_else(|| a_state.narrowed.get(&var));
                                let bv = b_h
                                    .and_then(|m| m.get(&var))
                                    .or_else(|| b_state.narrowed.get(&var));
                                let joined = join_narrow_values(av, bv)
                                    .unwrap_or_else(|| NarrowValue::Opaque(Box::new([])));
                                merged_h.insert(var, joined);
                            }
                            if !merged_h.is_empty() {
                                self.header_deltas.insert(root, merged_h);
                            }
                        }
                        let a_hk = self.header_not_undefined_kills.get(&root);
                        let b_hk = other.header_not_undefined_kills.get(&root);
                        if a_hk.is_some() || b_hk.is_some() {
                            let mut merged_hk: FxHashSet<Name> = FxHashSet::default();
                            for set in [a_hk, b_hk].into_iter().flatten() {
                                merged_hk.extend(
                                    set.iter()
                                        .filter(|k| {
                                            a_state.not_undefined.contains(*k)
                                                && b_state.not_undefined.contains(*k)
                                        })
                                        .cloned(),
                                );
                            }
                            if merged_hk.is_empty() {
                                self.header_not_undefined_kills.remove(&root);
                            } else {
                                self.header_not_undefined_kills.insert(root, merged_hk);
                            }
                        }
                    }
                }
            }
        }
        fn merge_call_name_maps(
            dst: &mut FxHashMap<ExprIdx, Box<[Name]>>,
            src: FxHashMap<ExprIdx, Box<[Name]>>,
        ) {
            for (call, names) in src {
                match dst.entry(call) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(names);
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        let mut set: FxHashSet<Name> = slot.get().iter().cloned().collect();
                        set.extend(names.iter().cloned());
                        *slot.get_mut() = set.into_iter().collect::<Vec<_>>().into_boxed_slice();
                    }
                }
            }
        }
        merge_call_name_maps(&mut self.rebound_calls, other.rebound_calls);
        merge_call_name_maps(&mut self.arg_rebound_calls, other.arg_rebound_calls);
        self.not_undefined_mutating_calls.extend(other.not_undefined_mutating_calls);
        self.by_ref_params.extend(other.by_ref_params);
        self.own_module_vars.extend(other.own_module_vars);
        self.call_mutable_module_vars.extend(other.call_mutable_module_vars);
        self.result.join_with(&other.result);
    }

    /// The flow value for `name` on entry to `stmt` (in a basic block) or `root` (in a
    /// multi-root loop entry) of `vertex`.
    pub(crate) fn get_value_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> Option<&NarrowValue> {
        let folded = fold_name(name);
        if let Some(stmt) = stmt {
            if let Some(pos) = self.stmt_pos.get(&stmt).copied() {
                if let Some(entries) =
                    self.block_deltas.get(&vertex).and_then(|map| map.get(&folded))
                {
                    let idx = entries.partition_point(|(write_pos, _)| *write_pos < pos);
                    if idx > 0 {
                        return Some(&entries[idx - 1].1);
                    }
                }
            }
        } else if let Some(val) = self.header_deltas.get(&root).and_then(|map| map.get(&folded)) {
            return Some(val);
        }
        self.result.block_in(vertex)?.narrowed.get(&folded)
    }

    /// The narrowed arm slice for `name` on entry to `stmt` (in a basic block) or `root` (in a
    /// multi-root loop entry) of `vertex`.
    pub(super) fn get_arms_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> Option<&[TypeId]> {
        narrow_value_arms(self.get_value_at(vertex, stmt, root, name)?)
    }

    /// Whether `name` is proven `<> Неопределено` on entry to `stmt` (in a basic block) or `root`
    /// (in a header/loop entry) of `vertex`.
    pub(super) fn is_not_undefined_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> bool {
        let Some(block_in) = self.result.block_in(vertex) else {
            return false;
        };
        let folded = fold_name(name);
        if !block_in.not_undefined.contains(&folded) {
            return false;
        }
        if let Some(stmt) = stmt {
            if let Some(pos) = self.stmt_pos.get(&stmt).copied() {
                if self
                    .block_not_undefined_kills
                    .get(&vertex)
                    .and_then(|kills| kills.get(&folded))
                    .is_some_and(|&kill_pos| kill_pos < pos)
                {
                    return false;
                }
            }
        } else if self
            .header_not_undefined_kills
            .get(&root)
            .is_some_and(|killed| killed.contains(&folded))
        {
            return false;
        }
        true
    }

    /// Whether any call inside `within` recorded in `self.rebound_calls` for `name` may run
    /// before `read`.
    pub(crate) fn expr_has_rebound_call_before_read(
        &self,
        body: &Body,
        within: ExprIdx,
        read: ExprId,
        name: &Name,
    ) -> bool {
        if self.rebound_calls.is_empty() {
            return false;
        }
        let folded = fold_name(name);
        expr_has_matching_call_before_read(body, within, within, read, &|expr| {
            self.rebound_calls.get(&expr).is_some_and(|names| names.iter().any(|n| n == &folded))
        })
    }

    /// Total number of per-variable statement delta entries retained across basic blocks.
    pub fn recorded_statement_states(&self) -> usize {
        self.block_deltas.values().flat_map(|m| m.values()).map(|v| v.len()).sum()
    }

    /// Number of call expressions retained for intra-expression invalidation.
    pub fn recorded_rebound_calls(&self) -> usize {
        self.rebound_calls.len()
    }

    /// Prebuilt inverted expression → CFG vertex index for O(1) lookups.
    pub fn expr_index(&self) -> &NarrowExprIndex {
        &self.expr_index
    }
}

impl std::ops::Deref for NarrowSolution {
    type Target = dataflow::DataflowResult<NarrowState>;

    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

#[allow(clippy::too_many_arguments, reason = "the solver's own inputs, prepared by its callers")]
fn solve_narrow_solution(
    cfg: Arc<cfg::ControlFlowGraph>,
    body: &Body,
    transfer: NarrowingTransfer<'_>,
    modes: hir_def::execution_env::CompilationModes,
    arg_rebound_calls: &FxHashMap<ExprIdx, Vec<Name>>,
    module_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    not_undefined_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    body_clone_ns: &mut u128,
) -> Option<NarrowSolution> {
    let initial = if modes.is_empty() {
        NarrowState::unreachable_bottom()
    } else {
        NarrowState::from_base_types(transfer.db, &transfer.base_types)
    };
    let classes = cfg.preproc_decision_classes(body, modes);
    if classes.is_empty() {
        let fold_transfer = transfer.clone();
        let clone_start = Instant::now();
        let body_cloned = body.clone();
        *body_clone_ns += clone_start.elapsed().as_nanos();
        let mut solver = dataflow::DataflowSolver::new(cfg, body_cloned, transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_inflationary_join(true);
        solver.set_initial_state(initial);
        let result = solver.solve().filter(|r| r.converged())?;
        let expr_index = NarrowExprIndex::build(body, result.cfg());
        return Some(NarrowSolution::new(
            &fold_transfer,
            body,
            result,
            arg_rebound_calls,
            module_mutating_calls,
            not_undefined_mutating_calls,
            expr_index,
        ));
    }
    let mut merged: Option<NarrowSolution> = None;
    for decisions in classes {
        let class_locals = crate::infer::active_local_bindings_for_preproc(
            body,
            &transfer.dead_stmts,
            Some(&decisions),
        );
        let class_transfer = transfer.clone().with_preproc_decisions(decisions, &class_locals);
        let fold_transfer = class_transfer.clone();
        let clone_start = Instant::now();
        let body_cloned = body.clone();
        *body_clone_ns += clone_start.elapsed().as_nanos();
        let mut solver =
            dataflow::DataflowSolver::new(Arc::clone(&cfg), body_cloned, class_transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_inflationary_join(true);
        solver.set_initial_state(initial.clone());
        let part_result = solver.solve().filter(|r| r.converged())?;
        let expr_index = if merged.is_none() {
            NarrowExprIndex::build(body, part_result.cfg())
        } else {
            NarrowExprIndex::default()
        };
        let part = NarrowSolution::new(
            &fold_transfer,
            body,
            part_result,
            arg_rebound_calls,
            module_mutating_calls,
            not_undefined_mutating_calls,
            expr_index,
        );
        match &mut merged {
            Some(acc) => acc.join_with(part),
            None => merged = Some(part),
        }
    }
    merged
}

/// Narrowing over `body` along `cfg`, the graph its caller holds for it.
pub fn narrow_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    cfg: Arc<cfg::ControlFlowGraph>,
    base_types: FxHashMap<Name, TypeId>,
) -> Option<NarrowSolution> {
    let transfer = NarrowingTransfer::new(db, base_types).with_cfg_metadata(&cfg, body);
    let (st, sf) =
        hir_def::execution_env::initial_server_mode_envs(hir_def::execution_env::EnvFlags::ALL);
    let modes = hir_def::execution_env::CompilationModes {
        desktop: [sf, st],
        mobile: hir_def::execution_env::MOBILE_ALL,
    };
    let mut body_clone_ns = 0u128;
    solve_narrow_solution(
        cfg,
        body,
        transfer,
        modes,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &mut body_clone_ns,
    )
}

#[allow(clippy::too_many_arguments, reason = "routed narrowing inputs passed directly")]
pub(crate) fn narrow_from_infer(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    infer_routed: &crate::infer::InferOwnerResult,
    flow: &crate::body_flow::BodyFlow,
    extra_bases: Option<&FxHashMap<Name, TypeId>>,
) -> Option<Arc<NarrowSolution>> {
    let _span = tracing::info_span!("narrow_query", ?file_id, ?owner).entered();
    let total_start = Instant::now();
    let body: &Body = flow.body();
    let cfg = flow.cfg(db);
    let resolve_ns = 0u128;
    let infer_ns = 0u128;

    let base_types_start = Instant::now();
    let mut base_types = build_base_types_for_body(
        db,
        body,
        Some(infer_routed.expr_types()),
        Some(infer_routed.binding_types()),
    );
    if let Some(extra) = extra_bases {
        for (name, &ty) in extra {
            base_types.entry(fold_name(name)).or_insert(ty);
        }
    }
    let base_types_ns = base_types_start.elapsed().as_nanos();

    let mut body_clone_ns = 0u128;

    let solve_start = Instant::now();
    let rejected_targets: FxHashSet<ExprIdx> =
        infer_routed.rejected_assignment_targets().iter().map(|id| id.to_idx()).collect();
    let form_member_targets: FxHashSet<ExprIdx> = infer_routed
        .assignment_target_resolutions()
        .iter()
        .filter_map(|(expr_id, resolution)| match resolution {
            crate::infer::BareNameResolution::Resolved {
                origin: crate::infer::BareNameOrigin::FormMember,
                ..
            } => Some(expr_id.to_idx()),
            _ => None,
        })
        .collect();
    let dead_stmts: FxHashSet<StmtIdx> =
        infer_routed.dead_stmts().iter().map(|s| s.to_idx()).collect();
    let paired_base = infer_routed.paired_base();
    let shadowed_guard_callees =
        shadowed_guard_callees_with_base(db, file_id, owner, body, paired_base);
    let shared_vars =
        crate::infer::module_variable_names(db, file_id, paired_base, body, &dead_stmts);
    let shadowed_pure_globals =
        if !shared_vars.call_mutable.is_empty() || body.params().any(|p| !body.binding(p).is_val) {
            shadowed_pure_global_callees_with_base(db, file_id, owner, body, paired_base)
        } else {
            FxHashSet::default()
        };
    let call_rebound = call_rebound_names(
        db,
        flow,
        &cfg,
        infer_routed,
        &shared_vars.call_mutable,
        &shadowed_guard_callees,
        &shadowed_pure_globals,
        &dead_stmts,
    )?;
    let arg_rebound_calls = call_rebound.arg_calls.clone();
    let module_mutating_calls = call_rebound.module_mutating_calls.clone();
    let not_undefined_mutating_calls = call_rebound.not_undefined_mutating_calls.clone();
    let transfer = NarrowingTransfer::new(db, base_types)
        .with_cfg_metadata(&cfg, body)
        .with_expr_types(infer_routed.expr_types())
        .with_builtin_first_arg_callees(crate::infer::builtin_first_arg_callees(
            body,
            infer_routed.call_arg_bindings(),
        ))
        .with_rejected_targets(rejected_targets)
        .with_form_member_targets(form_member_targets)
        .with_call_rebound(call_rebound)
        .with_shadowed_guard_callees(shadowed_guard_callees)
        .with_shared_module_vars(shared_vars)
        .with_dead_stmts(dead_stmts, body);
    let modes = crate::infer::owner_compilation_modes(db, file_id, owner);
    let solved = solve_narrow_solution(
        cfg,
        body,
        transfer,
        modes,
        &arg_rebound_calls,
        &module_mutating_calls,
        &not_undefined_mutating_calls,
        &mut body_clone_ns,
    );
    let solve_ns = solve_start.elapsed().as_nanos().saturating_sub(body_clone_ns);

    let stages = NarrowQueryStages {
        total_ns: total_start.elapsed().as_nanos(),
        resolve_ns,
        infer_ns,
        base_types_ns,
        body_clone_ns,
        solve_ns,
    };
    log_narrow_query_stages(owner, &stages);

    Some(Arc::new(solved?))
}

struct NarrowQueryStages {
    total_ns: u128,
    resolve_ns: u128,
    infer_ns: u128,
    base_types_ns: u128,
    body_clone_ns: u128,
    solve_ns: u128,
}

fn log_narrow_query_stages(owner: DefWithBodyId, stages: &NarrowQueryStages) {
    const SLOW_NS: u128 = 20_000_000;
    if stages.total_ns < SLOW_NS {
        return;
    }
    let to_us = |ns: u128| (ns / 1_000) as u64;
    tracing::info!(
        owner = ?owner,
        total_us = to_us(stages.total_ns),
        resolve_us = to_us(stages.resolve_ns),
        infer_us = to_us(stages.infer_ns),
        base_types_us = to_us(stages.base_types_ns),
        body_clone_us = to_us(stages.body_clone_ns),
        solve_us = to_us(stages.solve_ns),
        "narrow_query stages",
    );
}

/// The first read of each name: a flow-insensitive bootstrap the flow state overrides.
///
/// Method parameters are seeded from `binding_types` first (and marked seen even when untyped)
/// so a later assignment in another branch cannot retroactively type an earlier untyped parameter
/// read. Plain assignment targets are skipped because a target carries no read type; the first
/// read itself IS marked seen even when typed `Unknown`.
pub(super) fn build_base_types_for_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    per_body_types: Option<&FxHashMap<hir_def::ExprId, TypeId>>,
    binding_types: Option<&FxHashMap<hir_def::BindingId, TypeId>>,
) -> FxHashMap<Name, TypeId> {
    let unknown = db.unknown();
    let mut base_types: FxHashMap<Name, TypeId> = FxHashMap::default();
    let mut seen: FxHashSet<Name> = FxHashSet::default();
    if let Some(binding_types) = binding_types {
        for param_id in body.params() {
            let folded = fold_name(&body.binding(param_id).name);
            seen.insert(folded.clone());
            if let Some(&tid) = binding_types.get(&param_id) {
                if tid != unknown {
                    base_types.insert(folded, tid);
                }
            }
        }
    }
    let Some(per_body) = per_body_types else {
        return base_types;
    };
    let assign_targets: FxHashSet<ExprId> = body
        .stmts_iter()
        .filter_map(|(_, stmt)| match stmt {
            Stmt::Assign { target, .. } => Some(ExprId::from_idx(*target)),
            _ => None,
        })
        .collect();
    for (expr_id, expr) in body.exprs_iter() {
        if assign_targets.contains(&expr_id) || body.is_await_expression(expr_id.to_idx()) {
            continue;
        }
        if let Expr::Path(name) = expr {
            let Some(tid) = per_body.get(&expr_id).copied() else {
                continue;
            };
            let folded = fold_name(name);
            if seen.insert(folded.clone()) && tid != unknown {
                base_types.insert(folded, tid);
            }
        }
    }
    base_types
}
