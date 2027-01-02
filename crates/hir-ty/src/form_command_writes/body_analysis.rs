//! Intra-body write detection, def-use reachability, and CFG-ordered container-mutation
//! tracking for [`super::form_command_main_attr_writes`].

use std::cell::RefCell;
use std::collections::VecDeque;

use cfg::{CfgEdgeType, CfgVertex, NodeIndex};
use dataflow::reaching_defs::{DefSite, ReachingDefsResult, StatementReadIndex};
use hir_def::body::Body;
use hir_def::catch_class::call_receiver_and_method;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::{ExprId, IdConversion, LocalRange, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::fold_lower_per_char;

use super::{CompiledFlow, MainOrigin, MethodFlowCache};
use crate::infer::is_self_name;
use crate::possible_writes::defs_reaching_read_with_index;

const MUTATING_DATA_METHODS: &[&str] = &[
    "добавить",
    "add",
    "вставить",
    "insert",
    "удалить",
    "delete",
    "очистить",
    "clear",
    "сдвинуть",
    "move",
    "загрузить",
    "load",
    "загрузитьзначения",
    "loadvalues",
    "заполнитьзначения",
    "fillvalues",
    "заполнить",
    "fill",
    "сортировать",
    "sort",
    "свернуть",
    "groupby",
    "загрузитьколонку",
    "loadcolumn",
    "записать",
    "write",
];

/// Methods on a `НайтиСтроки` / `FindRows` result array that can introduce or replace
/// elements with detached values (as opposed to `Удалить`/`Сортировать`/`Сдвинуть`, which
/// only remove or reorder existing live rows).
const CONTAINER_INSERTING_METHODS: &[&str] = &[
    "добавить",
    "add",
    "вставить",
    "insert",
    "установить",
    "set",
    "загрузить",
    "load",
    "загрузитьзначения",
    "loadvalues",
    "заполнитьзначения",
    "fillvalues",
    "заполнить",
    "fill",
    "загрузитьколонку",
    "loadcolumn",
];

/// Methods on a data collection/table that return a live reference to a single row or
/// nested value belonging to the receiver (as opposed to detached copies like `Выгрузить`
/// or detached row-array containers like `НайтиСтроки`).
const ELEMENT_ACCESSOR_METHODS: &[&str] = &[
    "получить",
    "get",
    "найти",
    "find",
    "найтипоидентификатору",
    "findbyid",
    "добавить",
    "add",
    "вставить",
    "insert",
];

/// Methods that return a detached array whose *elements* are live references to rows of
/// the receiver (`НайтиСтроки` / `FindRows`). Mutating the array itself does not alter
/// saved data, whereas mutating an element of an unmutated result array does.
const ROW_ARRAY_METHODS: &[&str] = &["найтистроки", "findrows"];

/// Trace `base_expr` backwards through local variable alias assignments to the originating
/// `RowArray` allocation (`НайтиСтроки`) or parameter `DefSite`s, recording `mut_stmt` as an
/// element-inserting mutation of each originating container.
#[allow(clippy::too_many_arguments, reason = "internal helper over borrowed build artifacts")]
pub(super) fn record_container_mutation_origins(
    body: &Body,
    enclosing_stmt: &[Option<StmtId>],
    excluded: &FxHashSet<StmtId>,
    reaching: &ReachingDefsResult,
    read_index: &StatementReadIndex,
    mut_stmt: StmtId,
    base_expr: ExprIdx,
    out: &mut FxHashMap<DefSite, FxHashSet<StmtId>>,
) {
    let mut work = VecDeque::new();
    let mut visited = FxHashSet::default();
    work.push_back(base_expr);

    while let Some(expr_idx) = work.pop_front() {
        let Expr::Path(name) = body.expr_idx(expr_idx) else {
            continue;
        };
        let expr_id = ExprId::from_idx(expr_idx);
        let Some(stmt) =
            enclosing_stmt.get(u32::from(expr_id.into_raw()) as usize).copied().flatten()
        else {
            continue;
        };
        if excluded.contains(&stmt) {
            continue;
        }
        let lower = fold_lower_per_char(name.as_str());
        let Some(defs) =
            defs_reaching_read_with_index(body, reaching, &lower, expr_id, stmt, Some(read_index))
        else {
            continue;
        };
        for def in defs {
            if !visited.insert(def.def_site) {
                continue;
            }
            match def.def_site {
                DefSite::Parameter(_) => {
                    out.entry(def.def_site).or_default().insert(mut_stmt);
                }
                DefSite::Assignment(raw_stmt) => {
                    let def_stmt = StmtId::from_raw(raw_stmt);
                    if excluded.contains(&def_stmt) {
                        continue;
                    }
                    if let Stmt::Assign { target, value } = body.stmt(def_stmt) {
                        if !matches!(body.expr_idx(*target), Expr::Path(_)) {
                            continue;
                        }
                        if row_array_call_receiver(body, *value).is_some() {
                            out.entry(def.def_site).or_default().insert(mut_stmt);
                        } else if matches!(body.expr_idx(*value), Expr::Path(_)) {
                            work.push_back(*value);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

pub(super) struct BodyWriteAnalyzer<'a> {
    pub(super) body: &'a Body,
    pub(super) cache: &'a MethodFlowCache,
    pub(super) compiled: &'a CompiledFlow,
    pub(super) main_lower: &'a str,
    pub(super) allow_implicit_main: bool,
    pub(super) direct_params: u64,
    pub(super) array_params: u64,
    pub(super) block_mutated_at_entry: RefCell<FxHashMap<(DefSite, NodeIndex, bool), bool>>,
}

impl<'a> BodyWriteAnalyzer<'a> {
    pub(super) fn enclosing_stmt(&self, expr_id: ExprId) -> Option<StmtId> {
        self.cache.enclosing_stmt.get(u32::from(expr_id.into_raw()) as usize).copied().flatten()
    }

    fn is_expr_excluded(&self, expr_id: ExprId) -> bool {
        self.enclosing_stmt(expr_id).is_none_or(|stmt| self.compiled.excluded.contains(&stmt))
    }

    fn has_row_array_sources(&self) -> bool {
        self.compiled.has_row_array_calls || self.array_params != 0
    }

    pub(super) fn find_earliest_write(
        &self,
        source_map: &hir_def::BodySourceMap,
    ) -> Option<LocalRange> {
        let mut best: Option<LocalRange> = None;

        // 1. Direct property or index writes (`Объект.Поле = ...`, `Алиас[0] = ...`).
        //    Writing an index slot of a `RowArray` (`Выборка[0] = ...`) mutates only the
        //    local array container, whereas `Выборка[0].Поле = ...` mutates the live row.
        for (stmt_id, stmt) in self.body.stmts_iter() {
            if self.compiled.excluded.contains(&stmt_id) {
                continue;
            }
            let Stmt::Assign { target, .. } = stmt else {
                continue;
            };
            let base = match self.body.expr_idx(*target) {
                Expr::Field { base, .. } | Expr::Index { base, .. } => *base,
                _ => continue,
            };
            if self.compiled.reaching.proves_unreachable(ExprId::from_idx(*target)) {
                continue;
            }
            let Some(range) = source_map
                .stmt_range(stmt_id)
                .or_else(|| source_map.expr_range(ExprId::from_idx(*target)))
            else {
                continue;
            };
            if best.is_some_and(|prev| range.in_root().start() >= prev.in_root().start()) {
                continue;
            }
            if self.reaches_direct(base) {
                best = Some(range);
            }
        }

        // 2. Mutating method calls anywhere in reachable code (statements, RHS of
        //    assignments, conditions, returns, call arguments).
        for (expr_id, _) in self.body.exprs_iter() {
            let Some((receiver, method)) = method_call_target(self.body, expr_id.to_idx()) else {
                continue;
            };
            if !is_mutating_data_method(method) {
                continue;
            }
            if self.compiled.reaching.proves_unreachable(expr_id) || self.is_expr_excluded(expr_id)
            {
                continue;
            }
            let Some(range) = source_map.expr_range(expr_id) else {
                continue;
            };
            if best.is_some_and(|prev| range.in_root().start() >= prev.in_root().start()) {
                continue;
            }
            if self.reaches_direct(receiver) {
                best = Some(range);
            }
        }

        best
    }

    pub(super) fn arg_origin(&self, arg_expr: ExprIdx, call_stmt: StmtId) -> Option<MainOrigin> {
        if self.reaches_direct(arg_expr) {
            return Some(MainOrigin::Direct);
        }
        if !self.has_row_array_sources() {
            return None;
        }
        let mut work = VecDeque::new();
        if self.collect_row_array_receivers(arg_expr, call_stmt, &mut work)
            || self.reaches_direct_from_queue(work)
        {
            Some(MainOrigin::RowArray)
        } else {
            None
        }
    }

    fn reaches_direct(&self, start: ExprIdx) -> bool {
        let mut work = VecDeque::new();
        work.push_back(start);
        self.reaches_direct_from_queue(work)
    }

    /// Flat worklist reachability over the body's def-use graph. Each `DefSite` is expanded
    /// at most once per query, keeping cyclic loops and diamond merges strictly polynomial.
    fn reaches_direct_from_queue(&self, mut work: VecDeque<ExprIdx>) -> bool {
        let mut visited_defs: FxHashSet<DefSite> = FxHashSet::default();

        while let Some(expr_idx) = work.pop_front() {
            let expr_id = ExprId::from_idx(expr_idx);
            match self.body.expr_idx(expr_idx) {
                Expr::Path(name) => {
                    if self.expand_direct_var(expr_id, name.as_str(), &mut visited_defs, &mut work)
                    {
                        return true;
                    }
                }
                Expr::Field { base, field } => {
                    if self.allow_implicit_main {
                        if let Expr::Path(recv) = self.body.expr_idx(*base) {
                            let recv_lower = fold_lower_per_char(recv.as_str());
                            if is_self_name(&recv_lower)
                                && fold_lower_per_char(field.as_str()) == self.main_lower
                                && !self.is_self_shadowed(ExprId::from_idx(*base), &recv_lower)
                            {
                                return true;
                            }
                        }
                    }
                    work.push_back(*base);
                }
                Expr::Index { base, .. } => {
                    work.push_back(*base);
                    if self.has_row_array_sources() {
                        if let Some(anchor_stmt) = self.enclosing_stmt(expr_id) {
                            if self.collect_row_array_receivers(*base, anchor_stmt, &mut work) {
                                return true;
                            }
                        }
                    }
                }
                _ => {
                    if let Some((receiver, method)) = method_call_target(self.body, expr_idx) {
                        if is_element_accessor_method(method) {
                            work.push_back(receiver);
                            if self.has_row_array_sources() {
                                if let Some(anchor_stmt) = self.enclosing_stmt(expr_id) {
                                    if self.collect_row_array_receivers(
                                        receiver,
                                        anchor_stmt,
                                        &mut work,
                                    ) {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        false
    }

    fn expand_direct_var(
        &self,
        read_expr: ExprId,
        var_name: &str,
        visited_defs: &mut FxHashSet<DefSite>,
        work: &mut VecDeque<ExprIdx>,
    ) -> bool {
        let Some(stmt) = self.enclosing_stmt(read_expr) else {
            return false;
        };
        if self.compiled.excluded.contains(&stmt) {
            return false;
        }
        let lower = fold_lower_per_char(var_name);
        let Some(defs) = defs_reaching_read_with_index(
            self.body,
            &self.compiled.reaching,
            &lower,
            read_expr,
            stmt,
            Some(&self.compiled.read_index),
        ) else {
            return false;
        };

        // Unshadowed form main attribute: `DefSite::Unknown` reaches from method entry.
        if self.allow_implicit_main
            && lower == self.main_lower
            && !self.compiled.local_decls.contains(&lower)
            && defs.iter().any(|d| d.def_site == DefSite::Unknown)
        {
            return true;
        }

        // Every surviving `DefSite::MayWrite` in the compiled solution is a call argument
        // without `Знач` or `Выполнить` that may rebind this local before `read_expr`
        // (including earlier calls within the same expression).
        if defs.iter().any(|def| matches!(def.def_site, DefSite::MayWrite(_))) {
            return false;
        }

        for def in defs {
            if !visited_defs.insert(def.def_site) {
                continue;
            }
            match def.def_site {
                DefSite::Parameter(binding_id) => {
                    if self
                        .cache
                        .param_indices
                        .get(&binding_id)
                        .is_some_and(|&idx| idx < 64 && (self.direct_params & (1u64 << idx)) != 0)
                    {
                        return true;
                    }
                }
                DefSite::Assignment(raw_stmt) => {
                    let def_stmt = StmtId::from_raw(raw_stmt);
                    if !self.compiled.excluded.contains(&def_stmt) {
                        if let Stmt::Assign { target, value } = self.body.stmt(def_stmt) {
                            if matches!(self.body.expr_idx(*target), Expr::Path(_)) {
                                work.push_back(*value);
                            }
                        }
                    }
                }
                DefSite::ForEachLoop(binding_id) => {
                    if let Some(&(for_each_stmt, collection)) =
                        self.cache.for_each_collections.get(&binding_id)
                    {
                        work.push_back(collection);
                        if self.has_row_array_sources()
                            && self.collect_row_array_receivers(collection, for_each_stmt, work)
                        {
                            return true;
                        }
                    }
                }
                DefSite::VarDecl(_)
                | DefSite::ForLoop(_)
                | DefSite::Unknown
                | DefSite::MayWrite(_) => {}
            }
        }

        false
    }

    /// Trace `expr_idx` through local variable aliases for `RowArray` sources (`НайтиСтроки`
    /// or `array_params`) that have not had foreign elements inserted before `anchor_stmt`.
    /// Returns `true` immediately when an unmutated `array_params` parameter is reached;
    /// otherwise pushes each unmutated `НайтиСтроки` receiver onto `direct_work`.
    fn collect_row_array_receivers(
        &self,
        expr_idx: ExprIdx,
        anchor_stmt: StmtId,
        direct_work: &mut VecDeque<ExprIdx>,
    ) -> bool {
        if let Some(recv) = row_array_call_receiver(self.body, expr_idx) {
            direct_work.push_back(recv);
            return false;
        }
        if !matches!(self.body.expr_idx(expr_idx), Expr::Path(_)) {
            return false;
        }

        let mut alias_work = VecDeque::new();
        let mut visited_alias = FxHashSet::default();
        alias_work.push_back((expr_idx, false));

        while let Some((cur_idx, via_alias)) = alias_work.pop_front() {
            let Expr::Path(name) = self.body.expr_idx(cur_idx) else {
                continue;
            };
            let cur_id = ExprId::from_idx(cur_idx);
            let Some(stmt) = self.enclosing_stmt(cur_id) else {
                continue;
            };
            if self.compiled.excluded.contains(&stmt) {
                continue;
            }
            let lower = fold_lower_per_char(name.as_str());
            let Some(defs) = defs_reaching_read_with_index(
                self.body,
                &self.compiled.reaching,
                &lower,
                cur_id,
                stmt,
                Some(&self.compiled.read_index),
            ) else {
                continue;
            };
            if defs.iter().any(|def| matches!(def.def_site, DefSite::MayWrite(_))) {
                continue;
            }

            for def in defs {
                if !visited_alias.insert((def.def_site, via_alias)) {
                    continue;
                }
                match def.def_site {
                    DefSite::Parameter(binding_id) => {
                        let is_array_param =
                            self.cache.param_indices.get(&binding_id).is_some_and(|&idx| {
                                idx < 64 && (self.array_params & (1u64 << idx)) != 0
                            });
                        if is_array_param
                            && !self.is_container_mutated_before(def.def_site, anchor_stmt, false)
                        {
                            return true;
                        }
                    }
                    DefSite::Assignment(raw_stmt) => {
                        let def_stmt = StmtId::from_raw(raw_stmt);
                        if self.compiled.excluded.contains(&def_stmt) {
                            continue;
                        }
                        if let Stmt::Assign { target, value } = self.body.stmt(def_stmt) {
                            if !matches!(self.body.expr_idx(*target), Expr::Path(_)) {
                                continue;
                            }
                            if let Some(recv) = row_array_call_receiver(self.body, *value) {
                                // Only stop the backward CFG check at `origin_stmt` when reading
                                // the allocation's own variable directly; an alias surviving a
                                // loop iteration still points to the previous iteration's array
                                // even after `origin_stmt` rebinds the original variable.
                                let stop_at_origin = !via_alias;
                                if !self.is_container_mutated_before(
                                    def.def_site,
                                    anchor_stmt,
                                    stop_at_origin,
                                ) {
                                    direct_work.push_back(recv);
                                }
                            } else if matches!(self.body.expr_idx(*value), Expr::Path(_)) {
                                alias_work.push_back((*value, true));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        false
    }

    /// Whether an element-inserting mutation of the container created at `origin_def` can
    /// execute along a compiled CFG path after `origin_def` and before `read_stmt`.
    fn is_container_mutated_before(
        &self,
        origin_def: DefSite,
        read_stmt: StmtId,
        stop_at_origin: bool,
    ) -> bool {
        let Some(mut_stmts) = self.compiled.container_mutations.get(&origin_def) else {
            return false;
        };
        if mut_stmts.contains(&read_stmt) {
            return true;
        }
        let origin_stmt = if stop_at_origin {
            match origin_def {
                DefSite::Assignment(raw) => Some(StmtId::from_raw(raw)),
                _ => None,
            }
        } else {
            None
        };
        let cfg = &self.cache.cfg;
        let Some(read_node) =
            self.compiled.reaching.block_of_stmt(read_stmt).or_else(|| cfg.stmt_entry(read_stmt))
        else {
            return false;
        };

        if let Some(&read_pos) = self.cache.stmt_pos_in_block.get(&read_stmt) {
            let origin_pos_before = origin_stmt.and_then(|origin| {
                (self.compiled.reaching.block_of_stmt(origin) == Some(read_node))
                    .then(|| self.cache.stmt_pos_in_block.get(&origin).copied())
                    .flatten()
                    .filter(|&p| p < read_pos)
            });
            for &m in mut_stmts {
                if self.compiled.reaching.block_of_stmt(m) == Some(read_node) {
                    if let Some(&mut_pos) = self.cache.stmt_pos_in_block.get(&m) {
                        if mut_pos < read_pos && origin_pos_before.is_none_or(|op| mut_pos > op) {
                            return true;
                        }
                    }
                }
            }
            if origin_pos_before.is_some() {
                return false;
            }
        }

        let cache_key = (origin_def, read_node, stop_at_origin);
        if let Some(&cached) = self.block_mutated_at_entry.borrow().get(&cache_key) {
            return cached;
        }

        let mut visited: FxHashSet<NodeIndex> = FxHashSet::default();
        let mut queue = VecDeque::new();
        self.enqueue_active_predecessors(read_node, &mut visited, &mut queue);

        let mut found = false;
        while let Some(node) = queue.pop_front() {
            if let Some(CfgVertex::BasicBlock(block)) = cfg.vertex(node) {
                let mut stopped = false;
                for &s in block.statements().iter().rev() {
                    if mut_stmts.contains(&s) {
                        found = true;
                        break;
                    }
                    if Some(s) == origin_stmt {
                        stopped = true;
                        break;
                    }
                }
                if found {
                    break;
                }
                if stopped {
                    continue;
                }
            } else if origin_stmt.is_some() && cfg.source_stmt_id(node) == origin_stmt {
                continue;
            }
            self.enqueue_active_predecessors(node, &mut visited, &mut queue);
        }

        self.block_mutated_at_entry.borrow_mut().insert(cache_key, found);
        found
    }

    fn enqueue_active_predecessors(
        &self,
        node: NodeIndex,
        visited: &mut FxHashSet<NodeIndex>,
        queue: &mut VecDeque<NodeIndex>,
    ) {
        let cfg = &self.cache.cfg;
        for (pred, kind) in cfg.incoming_edges(node) {
            if !kind.is_executable() {
                continue;
            }
            if let Some(CfgVertex::PreprocCondition(cond)) = cfg.vertex(pred) {
                if let Some(&active) = self.compiled.choices.get(&cond.condition_range) {
                    match kind {
                        CfgEdgeType::TrueBranch if !active => continue,
                        CfgEdgeType::FalseBranch if active => continue,
                        _ => {}
                    }
                }
            }
            if visited.insert(pred) {
                queue.push_back(pred);
            }
        }
    }

    fn is_self_shadowed(&self, read_expr: ExprId, recv_lower: &str) -> bool {
        if self.compiled.local_decls.contains(recv_lower) {
            return true;
        }
        let Some(stmt) = self.enclosing_stmt(read_expr) else {
            return true;
        };
        let Some(defs) = defs_reaching_read_with_index(
            self.body,
            &self.compiled.reaching,
            recv_lower,
            read_expr,
            stmt,
            Some(&self.compiled.read_index),
        ) else {
            return true;
        };
        defs.iter().any(|def| def.def_site != DefSite::Unknown)
    }
}

pub(super) fn method_call_target(body: &Body, expr_idx: ExprIdx) -> Option<(ExprIdx, &str)> {
    let (Some(receiver), method) = call_receiver_and_method(body, expr_idx)? else {
        return None;
    };
    Some((receiver, method.as_str()))
}

fn row_array_call_receiver(body: &Body, expr_idx: ExprIdx) -> Option<ExprIdx> {
    let (receiver, method) = method_call_target(body, expr_idx)?;
    is_row_array_method(method).then_some(receiver)
}

fn is_mutating_data_method(name: &str) -> bool {
    let lower = fold_lower_per_char(name);
    MUTATING_DATA_METHODS.contains(&lower.as_str())
}

pub(super) fn is_container_inserting_method(name: &str) -> bool {
    let lower = fold_lower_per_char(name);
    CONTAINER_INSERTING_METHODS.contains(&lower.as_str())
}

fn is_element_accessor_method(name: &str) -> bool {
    let lower = fold_lower_per_char(name);
    ELEMENT_ACCESSOR_METHODS.contains(&lower.as_str())
}

pub(super) fn is_row_array_method(name: &str) -> bool {
    let lower = fold_lower_per_char(name);
    ROW_ARRAY_METHODS.contains(&lower.as_str())
}
