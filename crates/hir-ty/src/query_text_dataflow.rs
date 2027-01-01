use std::cell::Cell;
use std::sync::Arc;
use stdx::case::fold_lower_per_char;

use cfg::{CfgEdgeType, CfgVertex};
use dataflow::{DataflowSolver, Direction, Transfer};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{
    argument_passing_in_binding_for_db, classify_self_write_target, type_may_be_module_self,
    InferOwnerResult, SelfWriteTarget,
};
use crate::possible_writes::{argument_rebinding, Rebinding};
use crate::query_text_dataflow_scan::{
    bounded_str_replace, scan_str_template_layout, slice_has_str_template_placeholder,
    str_replace_embeds_replacement, StrReplaceScanCache,
};
pub(crate) use crate::query_text_dataflow_state::{collect_exc_edges, ExcEdges};
use crate::query_text_dataflow_state::{
    collect_shared_key_items, const_bool_expr, is_query_type_id, is_trivial_non_raising_stmt,
    query_constructor_args, retire_rewritten_key_siblings, transfer_flow_edge,
    transfer_flow_preproc_edge, AbsVal, AssignRewriteCtx, AssignTarget, BitSet, EvalUse,
    FlowObservations, FlowState, LitOrigin, OriginState, OwnedAssignTarget, Reach,
};
use crate::query_text_executed::{as_method_call, is_any_of};

pub(crate) use crate::query_text_executed::refine_query_at_use_site;
pub use crate::query_text_executed::{
    executed_query_texts, executed_query_texts_effective, ExecutedQueryText,
};

/// How a tracked byte span inside a query string literal matches a `СтрЗаменить` search needle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanMatchKind {
    /// Any non-empty replacement overlapping `match_range` (e.g. `SDBL_LIKE_EXPR` keyword..pattern).
    Overlap,
    /// A replacement matching a whole dot-separated segment (or contiguous run of segments)
    /// inside `match_range` (e.g. `SDBL_TABLE_REF` for `QueryToMissingMetadata`).
    WholeSegment,
}

/// A tracked byte span inside a query string literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedQuerySpan {
    /// Diagnostic key range used by callers to look up the span in [`QueryLiteralFlowFacts`].
    pub key_range: (u32, u32),
    /// Byte range inside `query_text` checked against `СтрЗаменить` / `СтрШаблон`.
    pub match_range: (u32, u32),
    /// Matching rule for `СтрЗаменить` needles.
    pub match_kind: SpanMatchKind,
}

pub use crate::query_text_dataflow_state::QueryLiteralFlowFacts;

#[derive(Debug, Clone, Copy)]
struct TrackedSpanItem {
    lit_idx: usize,
    span: TrackedQuerySpan,
}

const QUERY_FLOW_WORK_BUDGET: usize = 1_000_000;
pub(crate) const MAX_CONST_STR_BYTES: usize = 16_384;
const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;

/// Computes [`QueryLiteralFlowFacts`] for all `literals` of `flow` in one forward CFG fixpoint
/// pass over `flow.cfg(db)` combined with `infer`'s inferred receiver types and resolved call
/// bindings.
///
/// Tracks scalar string variables and unshared local `Query` objects (`З.Текст` / `З.Text`).
/// Writes to containers, arbitrary object fields, or shared `Query` aliases conservatively escape.
///
/// Known deliberate boundaries (`shortcut:`):
/// - shortcut: container elements (`Тексты[0]`) and arbitrary object fields (`Д.Шаблон`,
///   `Д.Запрос`) conservatively escape; upgrade when `hir-ty` adds sound local container/field
///   alias analysis.
/// - shortcut: no path-sensitive boolean correlation (`guarded_vars`/`bool_equivs`), upgrade only
///   if real 1C codebases routinely route ADO SQL and SDBL through shared flag-correlated locals.
/// - shortcut: `СтрЗаменить`/`СтрШаблон` touching a LIKE span is treated as an effective rewrite
///   without re-parsing resulting SDBL or tracking dormant LIKEs re-broken by later edits, upgrade
///   only if real code replaces one computed LIKE with another computed LIKE.
/// - shortcut: no symbolic exception-freedom analysis beyond trivial literal/path assignments and
///   pure platform inspectors; statements inside `Попытка` conservatively route to `Исключение`.
///
/// Returns `None` if the CFG solver exhausted its work/iteration budget or did not converge.
pub fn query_literal_flow_facts(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    is_method: bool,
    referenced_module_vars: &FxHashSet<String>,
    literals: &[(ExprId, &str, &[TrackedQuerySpan])],
) -> Option<FxHashMap<ExprId, QueryLiteralFlowFacts>> {
    if literals.is_empty() {
        return Some(FxHashMap::default());
    }

    let body = flow.body();
    let cfg = flow.cfg(db);

    let mut tracked_items: Vec<TrackedSpanItem> = Vec::new();
    let mut lit_meta: FxHashMap<ExprId, (usize, std::ops::Range<usize>)> = FxHashMap::default();
    let mut lit_query_texts: Vec<&str> = Vec::with_capacity(literals.len());
    for (lit_idx, &(expr_id, query_text, spans)) in literals.iter().enumerate() {
        lit_query_texts.push(query_text);
        let start = tracked_items.len();
        for &span in spans {
            tracked_items.push(TrackedSpanItem { lit_idx, span });
        }
        lit_meta.insert(expr_id, (lit_idx, start..tracked_items.len()));
    }
    let shared_key_items = collect_shared_key_items(tracked_items.len(), |i| {
        (tracked_items[i].lit_idx, tracked_items[i].span.key_range)
    });

    let torn_methods = infer.text_flow().torn_methods(db);
    let mut builtin_calls: FxHashSet<ExprId> = FxHashSet::default();
    let mut arg_rebinding: FxHashMap<ExprId, Rebinding> = FxHashMap::default();
    for binding in infer.call_arg_bindings() {
        let facts = &binding.candidate.resolution.candidates;
        if !facts.is_empty() && facts.iter().all(|fact| fact.id.is_builtin()) {
            let shadowed_by_torn = !torn_methods.is_empty()
                && match body.expr(binding.call_expr) {
                    Expr::Path(name) => {
                        torn_methods.contains(&intern::NormName::intern(name.as_str()))
                    }
                    Expr::Call { callee, .. } => matches!(
                        body.expr_idx(*callee),
                        Expr::Path(name)
                            if torn_methods.contains(&intern::NormName::intern(name.as_str()))
                    ),
                    _ => false,
                };
            if !shadowed_by_torn {
                builtin_calls.insert(binding.call_expr);
            }
        }
        for (pos, &arg) in binding.args.iter().enumerate() {
            let rebind = argument_rebinding(argument_passing_in_binding_for_db(db, binding, pos));
            arg_rebinding.insert(arg, rebind);
        }
    }

    let mut bare_assign_targets: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut field_assign_targets: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut for_each_vars: FxHashSet<BindingId> = FxHashSet::default();
    let mut body_has_dynamic_eval = false;
    let mut body_has_goto = false;
    for (_, stmt) in body.stmts_iter() {
        match stmt {
            Stmt::Assign { target, .. } => match body.expr_idx(*target) {
                Expr::Path(_) => {
                    bare_assign_targets.insert(*target);
                }
                Expr::Field { .. } => {
                    field_assign_targets.insert(*target);
                }
                _ => {}
            },
            Stmt::ForEach { var, .. } => {
                for_each_vars.insert(BindingId::from_idx(*var));
            }
            Stmt::Execute { .. } => body_has_dynamic_eval = true,
            Stmt::Goto(_) => body_has_goto = true,
            _ => {}
        }
    }

    let mut read_vars: FxHashSet<String> = FxHashSet::default();
    let mut query_typed_vars: FxHashSet<String> = FxHashSet::default();
    let mut query_text_read_vars: FxHashSet<String> = FxHashSet::default();
    let mut const_str_roots: Vec<ExprIdx> = Vec::new();
    let mut assign_rhs_by_dst: FxHashMap<String, Vec<ExprIdx>> = FxHashMap::default();
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, value } = stmt {
            if let Expr::Path(name) = body.expr_idx(*target) {
                assign_rhs_by_dst
                    .entry(fold_lower_per_char(name.as_str()))
                    .or_default()
                    .push(*value);
            }
        }
    }
    for (expr_id, expr) in body.exprs_iter() {
        match expr {
            Expr::Path(name) => {
                let var = fold_lower_per_char(name.as_str());
                if !bare_assign_targets.contains(&expr_id.to_idx()) {
                    read_vars.insert(var.clone());
                }
                if infer.type_id_of_expr(expr_id).is_some_and(|ty| is_query_type_id(db, ty)) {
                    query_typed_vars.insert(var);
                }
            }
            Expr::Field { base, field }
                if is_any_of(field, &["Текст", "Text"])
                    && !field_assign_targets.contains(&expr_id.to_idx()) =>
            {
                collect_query_text_read_bases(body, *base, &mut query_text_read_vars);
            }
            Expr::BinaryOp { op: BinaryOp::Add, lhs, rhs } => {
                const_str_roots.push(*lhs);
                const_str_roots.push(*rhs);
            }
            Expr::Call { callee, args } => {
                if let Expr::Path(name) = body.expr_idx(*callee) {
                    if is_any_of(name, &["Вычислить", "Eval"]) {
                        body_has_dynamic_eval = true;
                    } else if is_any_of(
                        name,
                        &[
                            "СтрЗаменить",
                            "StrReplace",
                            "СтрШаблон",
                            "StrTemplate",
                            "ВРег",
                            "Upper",
                            "НРег",
                            "Lower",
                            "СокрЛ",
                            "TrimL",
                            "СокрП",
                            "TrimR",
                            "СокрЛП",
                            "TrimAll",
                            "Строка",
                            "String",
                        ],
                    ) {
                        const_str_roots.extend(args.iter().copied());
                    }
                }
            }
            _ => {}
        }
    }

    // Keep constant-only string facts only for variables that feed string operations so bodies
    // with hundreds of unrelated string literals stay O(1) in state size.
    let mut const_str_vars: FxHashSet<String> = FxHashSet::default();
    if !const_str_roots.is_empty() {
        let mut visited: FxHashSet<ExprIdx> = FxHashSet::default();
        collect_expr_paths(body, &const_str_roots, &mut visited, &mut const_str_vars);
        let mut worklist: Vec<String> = const_str_vars.iter().cloned().collect();
        let mut rhs_paths: FxHashSet<String> = FxHashSet::default();
        while let Some(dst) = worklist.pop() {
            if let Some(rhss) = assign_rhs_by_dst.get(&dst) {
                rhs_paths.clear();
                collect_expr_paths(body, rhss, &mut visited, &mut rhs_paths);
                for var in rhs_paths.drain() {
                    if const_str_vars.insert(var.clone()) {
                        worklist.push(var);
                    }
                }
            }
        }
    }

    let mut param_names: FxHashSet<String> = FxHashSet::default();
    let mut byref_params: FxHashSet<String> = FxHashSet::default();
    if is_method {
        for param in body.params() {
            let binding = body.binding(param);
            let name = fold_lower_per_char(binding.name.as_str());
            if !binding.is_val {
                byref_params.insert(name.clone());
            }
            param_names.insert(name);
        }
    }

    let mut compilations =
        infer.text_flow().compilations(body, infer.owner(), infer.implicit_locals());
    if compilations.is_empty() {
        compilations.push(crate::infer::TextCompilation::default());
    }
    let local_writes = &infer.text_flow().local_writes;
    let enclosing = body.build_enclosing_stmt_index();
    let lit_enclosing: Vec<Option<StmtId>> = literals
        .iter()
        .map(|&(expr_id, _, _)| {
            enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten()
        })
        .collect();

    // Statements whose bare local assignment target is never read outside the statement itself
    // (outside loops/`Goto`): evicting dead locals immediately keeps state O(1) across long
    // straight-line sequences of template holders.
    let mut dead_after_assign_stmts: FxHashSet<StmtId> = FxHashSet::default();
    if !body_has_dynamic_eval && !body_has_goto {
        let mut loop_stmts: FxHashSet<StmtId> = FxHashSet::default();
        let top_stmts: Vec<StmtIdx> = body.body_stmts().map(IdConversion::to_idx).collect();
        collect_loop_stmts(body, &top_stmts, false, &mut loop_stmts);
        let mut read_site: FxHashMap<String, Option<StmtId>> = FxHashMap::default();
        for (expr_id, expr) in body.exprs_iter() {
            if let Expr::Path(name) = expr {
                if bare_assign_targets.contains(&expr_id.to_idx()) {
                    continue;
                }
                let var = fold_lower_per_char(name.as_str());
                let enc = enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten();
                read_site
                    .entry(var)
                    .and_modify(|slot| {
                        if *slot != enc {
                            *slot = None;
                        }
                    })
                    .or_insert(enc);
            }
        }
        for (stmt_id, stmt) in body.stmts_iter() {
            if loop_stmts.contains(&stmt_id) {
                continue;
            }
            if let Stmt::Assign { target, .. } = stmt {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    let var = fold_lower_per_char(name.as_str());
                    if read_site.get(&var).is_some_and(|slot| *slot == Some(stmt_id)) {
                        dead_after_assign_stmts.insert(stmt_id);
                    }
                }
            }
        }
    }

    let mut remaining_work = QUERY_FLOW_WORK_BUDGET;
    let remaining_scan_bytes = Cell::new(MAX_SCAN_BYTES);
    let mut attested = BitSet::default();
    let mut compiled_any = BitSet::default();
    let mut all_rewritten = vec![true; tracked_items.len()];
    let mut self_rewritten_any = BitSet::default();
    let mut modified_used_any = BitSet::default();
    let mut unrewritten_escaped_any = BitSet::default();

    for compilation in &compilations {
        let label_flow =
            crate::value_origin::compiled_labels(body, infer.owner(), &compilation.excluded);
        let active_cfg = match &label_flow {
            Some(lf) => lf.cfg(db),
            None => Arc::clone(&cfg),
        };
        let active_body = label_flow.as_ref().map_or(body, BodyFlow::body);

        let mut escaping_module_vars = referenced_module_vars.clone();
        let mut local_only_vars = param_names.clone();
        for param in &param_names {
            escaping_module_vars.remove(param);
        }
        for (stmt_id, stmt) in active_body.stmts_iter() {
            if compilation.excluded.contains(&stmt_id) {
                continue;
            }
            match stmt {
                Stmt::VarDecl { bindings } if is_method => {
                    for &var in bindings.iter() {
                        let name = fold_lower_per_char(active_body.binding_idx(var).name.as_str());
                        escaping_module_vars.remove(&name);
                        local_only_vars.insert(name);
                    }
                }
                Stmt::Assign { target, .. } => {
                    if let Expr::Path(name) = active_body.expr_idx(*target) {
                        let target_id = ExprId::from_idx(*target);
                        let var = fold_lower_per_char(name.as_str());
                        let is_private_local = local_writes.contains(&target_id)
                            || compilation.declared_writes.contains(&target_id);
                        if is_private_local {
                            local_only_vars.insert(var);
                        } else if !param_names.contains(&var) {
                            escaping_module_vars.insert(var);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut exit_escaping_vars = byref_params.clone();
        exit_escaping_vars.extend(escaping_module_vars.iter().cloned());

        let exc_edges = collect_exc_edges(&active_cfg);

        let ctx = QueryFlowCtx {
            db,
            infer,
            builtin_calls: &builtin_calls,
            arg_rebinding: &arg_rebinding,
            for_each_vars: &for_each_vars,
            lit_meta: &lit_meta,
            tracked_items: &tracked_items,
            shared_key_items: &shared_key_items,
            lit_query_texts: &lit_query_texts,
            dead_after_assign_stmts: &dead_after_assign_stmts,
            escaping_module_vars: &escaping_module_vars,
            exit_escaping_vars: &exit_escaping_vars,
            byref_params: &byref_params,
            local_only_vars: &local_only_vars,
            read_vars: &read_vars,
            const_str_vars: &const_str_vars,
            query_typed_vars: &query_typed_vars,
            query_text_read_vars: &query_text_read_vars,
            exc_edges: &exc_edges,
            remaining_scan_bytes: &remaining_scan_bytes,
            body_has_dynamic_eval,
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
            QueryOriginTransfer { ctx },
        );
        solver.set_direction(Direction::Forward);
        solver.set_max_iterations(max_iterations);
        if !solver.set_bottom_factory_with_work(FlowState::unreached, 1, &mut spend) {
            return None;
        }
        solver.set_initial_state(FlowState::entering(Reach::reached(OriginState::default())));

        let result = solver.solve_with_work(&mut spend)?;
        if !result.converged() {
            return None;
        }

        // Phase 2: replay each reachable CFG vertex once from its converged entry state.
        let mut obs = FlowObservations::default();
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
                                Some(&mut obs),
                            );
                        }
                    }
                }
                CfgVertex::Conditional(cond) => {
                    ctx.step_root_expr(
                        cond.condition,
                        &mut state,
                        active_body,
                        false,
                        Some(&mut obs),
                    );
                }
                CfgVertex::WhileHeader(header) => {
                    ctx.step_root_expr(
                        header.condition,
                        &mut state,
                        active_body,
                        false,
                        Some(&mut obs),
                    );
                }
                CfgVertex::LoopEntry(entry) => {
                    for &root in entry.roots() {
                        ctx.step_root_expr(root, &mut state, active_body, true, Some(&mut obs));
                    }
                }
                CfgVertex::Exit => {
                    ctx.escape_vars(&state, ctx.exit_escaping_vars, Some(&mut obs));
                    for (var, val) in &state.query_texts {
                        if !ctx.query_text_read_vars.contains(var) {
                            obs.escape_origin(val);
                            obs.escape_whole_origin(val);
                        }
                    }
                }
                CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_)
                | CfgVertex::Try
                | CfgVertex::PreprocCondition(_) => {}
            }
        }

        if remaining_scan_bytes.get() == 0 {
            return None;
        }
        attested.union_in_place(&obs.attested);
        self_rewritten_any.union_in_place(&obs.self_rewritten_lits);
        modified_used_any.union_in_place(&obs.modified_used_lits);
        unrewritten_escaped_any.union_in_place(&obs.unrewritten_escaped_lits);
        for (item_idx, item) in tracked_items.iter().enumerate() {
            let excluded = lit_enclosing[item.lit_idx]
                .is_some_and(|stmt| compilation.excluded.contains(&stmt));
            if !excluded && obs.evaluated.contains(item_idx) {
                compiled_any.insert(item_idx);
                all_rewritten[item_idx] &=
                    obs.substituted.contains(item_idx) && !obs.escaped.contains(item_idx);
            }
        }
    }

    let mut facts = FxHashMap::default();
    for (&expr_id, &(lit_idx, ref range)) in &lit_meta {
        let mut attested_vec: Vec<(u32, u32)> = range
            .clone()
            .filter(|&item_idx| attested.contains(item_idx))
            .map(|item_idx| tracked_items[item_idx].span.key_range)
            .collect();
        attested_vec.sort_unstable();
        attested_vec.dedup();
        let mut rewritten_vec: Vec<(u32, u32)> = range
            .clone()
            .filter(|&item_idx| compiled_any.contains(item_idx) && all_rewritten[item_idx])
            .map(|item_idx| tracked_items[item_idx].span.key_range)
            .collect();
        rewritten_vec.sort_unstable();
        rewritten_vec.dedup();
        facts.insert(
            expr_id,
            QueryLiteralFlowFacts {
                rewritten_anywhere: self_rewritten_any.contains(lit_idx)
                    && !unrewritten_escaped_any.contains(lit_idx),
                modified_before_use: (self_rewritten_any.contains(lit_idx)
                    || modified_used_any.contains(lit_idx))
                    && !unrewritten_escaped_any.contains(lit_idx),
                attested_ranges: attested_vec.into_boxed_slice(),
                rewritten_ranges: rewritten_vec.into_boxed_slice(),
            },
        );
    }
    Some(facts)
}

#[derive(Clone, Copy)]
struct QueryFlowCtx<'a> {
    db: &'a dyn HirDatabase,
    infer: &'a InferOwnerResult,
    builtin_calls: &'a FxHashSet<ExprId>,
    arg_rebinding: &'a FxHashMap<ExprId, Rebinding>,
    for_each_vars: &'a FxHashSet<BindingId>,
    lit_meta: &'a FxHashMap<ExprId, (usize, std::ops::Range<usize>)>,
    tracked_items: &'a [TrackedSpanItem],
    shared_key_items: &'a BitSet,
    lit_query_texts: &'a [&'a str],
    dead_after_assign_stmts: &'a FxHashSet<StmtId>,
    escaping_module_vars: &'a FxHashSet<String>,
    exit_escaping_vars: &'a FxHashSet<String>,
    byref_params: &'a FxHashSet<String>,
    local_only_vars: &'a FxHashSet<String>,
    read_vars: &'a FxHashSet<String>,
    const_str_vars: &'a FxHashSet<String>,
    query_typed_vars: &'a FxHashSet<String>,
    query_text_read_vars: &'a FxHashSet<String>,
    exc_edges: &'a ExcEdges,
    remaining_scan_bytes: &'a Cell<usize>,
    body_has_dynamic_eval: bool,
    preproc_choices: &'a FxHashMap<hir_def::LocalRange, bool>,
    excluded_stmts: &'a FxHashSet<StmtId>,
}

struct QueryOriginTransfer<'a> {
    ctx: QueryFlowCtx<'a>,
}

impl Transfer<FlowState> for QueryOriginTransfer<'_> {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &FlowState, body: &Body) -> FlowState {
        let mut next = state.clone();
        self.transfer_stmt_in_place(stmt_id, &mut next, body);
        next
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut FlowState, body: &Body) {
        let Reach::Reached(normal) = &mut state.normal else {
            *state = FlowState::unreached();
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

    fn transfer_expr(&self, expr_id: ExprId, state: &FlowState, body: &Body) -> FlowState {
        let Reach::Reached(input) = &state.normal else {
            return FlowState::unreached();
        };
        let const_branch = const_bool_expr(body, expr_id.to_idx());
        let mut exceptional = state.exceptional.clone();
        let track_exc = self.ctx.exc_edges.exprs.contains(&expr_id)
            && !matches!(body.expr(expr_id), Expr::Literal(_));
        if track_exc {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        let mut normal = (**input).clone();
        self.ctx.step_root_expr(expr_id, &mut normal, body, false, None);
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

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &FlowState) -> FlowState {
        transfer_flow_edge(edge_kind, state)
    }

    fn transfer_preproc_edge(
        &self,
        condition: hir_def::LocalRange,
        taken: bool,
        state: &mut FlowState,
    ) {
        transfer_flow_preproc_edge(self.ctx.preproc_choices, condition, taken, state);
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut FlowState, body: &Body) {
        let Reach::Reached(input) = &state.normal else {
            *state = FlowState::unreached();
            return;
        };
        let skipped = if self.ctx.for_each_vars.contains(&loop_var) {
            Reach::Reached(input.clone())
        } else {
            Reach::Unreached
        };
        let mut normal = (**input).clone();
        let name = fold_lower_per_char(body.binding(loop_var).name.as_str());
        normal.kill_var(&name);
        if self.ctx.for_each_vars.contains(&loop_var) && self.ctx.query_typed_vars.contains(&name) {
            normal.possibly_rebound.insert(name.clone());
        }
        if self.ctx.query_typed_vars.contains(&name) {
            normal.assigned_non_query.insert(name);
        }
        let mut exceptional = state.exceptional.clone();
        if self.ctx.exc_edges.loop_vars.contains(&loop_var) {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        *state =
            FlowState { normal: Reach::reached(normal), exceptional, skipped, const_branch: None };
    }

    fn follows_possible_failures(&self) -> bool {
        true
    }
}

impl QueryFlowCtx<'_> {
    fn retire_siblings(
        &self,
        passthrough: &mut BitSet,
        templated: &mut BitSet,
        touched: &FxHashSet<(usize, (u32, u32))>,
        obs: Option<&mut FlowObservations>,
    ) {
        let key_of =
            |i: usize| (self.tracked_items[i].lit_idx, self.tracked_items[i].span.key_range);
        retire_rewritten_key_siblings(passthrough, templated, touched, key_of, obs);
    }

    fn charge_scan(&self, bytes: usize) -> bool {
        let left = self.remaining_scan_bytes.get();
        if bytes >= left {
            self.remaining_scan_bytes.set(0);
            false
        } else {
            self.remaining_scan_bytes.set(left - bytes);
            true
        }
    }

    fn is_unshared_query(&self, var: &str, state: &OriginState) -> bool {
        !self.escaping_module_vars.contains(var) && state.unshared_queries.contains(var)
    }

    fn is_tracked_local(&self, var: &str) -> bool {
        self.body_has_dynamic_eval
            || self.read_vars.contains(var)
            || self.exit_escaping_vars.contains(var)
    }

    fn store_var(&self, state: &mut OriginState, var: String, val: LitOrigin) {
        if !val.has_origin_facts() && !self.const_str_vars.contains(&var) {
            state.vars.remove(&var);
        } else {
            state.set_var(var, val);
        }
    }

    fn is_resolved_builtin_call(&self, expr: ExprIdx, body: &Body) -> bool {
        let call_id = ExprId::from_idx(expr);
        self.builtin_calls.contains(&call_id)
            || matches!(
                body.expr_idx(expr),
                Expr::Call { callee, .. } if self.builtin_calls.contains(&ExprId::from_idx(*callee))
            )
    }

    fn is_query_receiver(&self, expr: ExprIdx, state: &OriginState, body: &Body) -> bool {
        if let Expr::Path(name) = body.expr_idx(expr) {
            let var = fold_lower_per_char(name.as_str());
            if state.must_queries.contains(&var) {
                return true;
            }
            if state.assigned_non_query.contains(&var)
                || state.possibly_rebound.contains(&var)
                || (state.module_vars_rebound && !self.local_only_vars.contains(&var))
            {
                return false;
            }
        }
        if matches!(body.expr_idx(expr), Expr::New { .. })
            && query_constructor_args(self.db, self.infer, body, expr).is_some()
        {
            return true;
        }
        self.infer
            .type_id_of_expr(ExprId::from_idx(expr))
            .is_some_and(|ty| is_query_type_id(self.db, ty))
    }

    fn escape_vars(
        &self,
        state: &OriginState,
        vars: &FxHashSet<String>,
        obs: Option<&mut FlowObservations>,
    ) {
        let Some(obs) = obs else {
            return;
        };
        for (var, val) in &state.vars {
            if vars.contains(var) {
                obs.escape_origin(val);
                obs.escape_whole_origin(val);
            }
        }
        for (var, val) in &state.query_texts {
            if vars.contains(var) {
                obs.escape_origin(val);
                obs.escape_whole_origin(val);
            }
        }
    }

    fn pre_assign_lits(
        &self,
        target: ExprIdx,
        state: &OriginState,
        body: &Body,
    ) -> (BitSet, Option<OwnedAssignTarget>) {
        let (held, assign_target) = match body.expr_idx(target) {
            Expr::Path(name) => {
                let var = fold_lower_per_char(name.as_str());
                (state.vars.get(&var), Some(OwnedAssignTarget::Var(var)))
            }
            Expr::Field { base, field }
                if is_any_of(field, &["Текст", "Text"])
                    && self.is_query_receiver(*base, state, body) =>
            {
                if let Expr::Path(q_name) = body.expr_idx(*base) {
                    let q_var = fold_lower_per_char(q_name.as_str());
                    if self.is_unshared_query(&q_var, state) {
                        (state.query_texts.get(&q_var), Some(OwnedAssignTarget::QueryText(q_var)))
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        let Some(origin) = held else {
            return (BitSet::default(), None);
        };
        let mut out = BitSet::default();
        for lit_idx in origin.whole_lits.iter() {
            if !state.escaped_lits.contains(lit_idx) {
                out.insert(lit_idx);
            }
        }
        if out.is_empty() {
            (out, None)
        } else {
            (out, assign_target)
        }
    }

    fn invalidate_module_vars_on_call(
        &self,
        state: &mut OriginState,
        byref_target: Option<AssignTarget<'_>>,
        mut obs: Option<&mut FlowObservations>,
    ) {
        for (var, val) in &state.vars {
            if self.exit_escaping_vars.contains(var) {
                let skip_whole = byref_target == Some(AssignTarget::Var(var.as_str()));
                if !skip_whole {
                    state.escaped_lits.union_in_place(&val.whole_lits);
                }
                if let Some(obs) = obs.as_deref_mut() {
                    obs.escape_origin(val);
                    if !skip_whole {
                        obs.escape_whole_origin(val);
                    }
                }
            }
        }
        for (var, val) in &state.query_texts {
            if self.exit_escaping_vars.contains(var) {
                let skip_whole = byref_target == Some(AssignTarget::QueryText(var.as_str()));
                if !skip_whole {
                    state.escaped_lits.union_in_place(&val.whole_lits);
                }
                if let Some(obs) = obs.as_deref_mut() {
                    obs.escape_origin(val);
                    if !skip_whole {
                        obs.escape_whole_origin(val);
                    }
                }
            }
        }
        state.vars.retain(|v, val| {
            if self.local_only_vars.contains(v) && !self.byref_params.contains(v) {
                true
            } else if byref_target == Some(AssignTarget::Var(v.as_str())) {
                val.strip_for_invalidation()
            } else {
                false
            }
        });
        state.query_texts.retain(|v, val| {
            if self.local_only_vars.contains(v) && !self.byref_params.contains(v) {
                true
            } else if byref_target == Some(AssignTarget::QueryText(v.as_str())) {
                val.strip_for_invalidation()
            } else {
                false
            }
        });
        state
            .must_queries
            .retain(|v| self.local_only_vars.contains(v) && !self.byref_params.contains(v));
        state.unshared_queries.retain(|v| !self.byref_params.contains(v));
        for var in self.byref_params {
            if self.query_typed_vars.contains(var) {
                state.possibly_rebound.insert(var.clone());
            }
        }
        state.module_vars_rebound = true;
    }

    fn escape_all_scope_vars(&self, state: &mut OriginState, obs: Option<&mut FlowObservations>) {
        for val in state.vars.values() {
            state.escaped_lits.union_in_place(&val.whole_lits);
        }
        for val in state.query_texts.values() {
            state.escaped_lits.union_in_place(&val.whole_lits);
        }
        if let Some(obs) = obs {
            for val in state.vars.values() {
                obs.escape_origin(val);
                obs.escape_whole_origin(val);
            }
            for val in state.query_texts.values() {
                obs.escape_origin(val);
                obs.escape_whole_origin(val);
            }
        }
        state.vars.clear();
        state.query_texts.clear();
        for var in state.must_queries.drain() {
            state.possibly_rebound.insert(var);
        }
        for var in self.query_typed_vars {
            state.possibly_rebound.insert(var.clone());
        }
        state.unshared_queries.clear();
        state.module_vars_rebound = true;
    }

    fn share_query_var(
        &self,
        var: &str,
        state: &mut OriginState,
        obs: Option<&mut FlowObservations>,
    ) {
        if let Some(existing) = state.query_texts.remove(var) {
            state.escaped_lits.union_in_place(&existing.whole_lits);
            if let Some(obs) = obs {
                obs.escape_origin(&existing);
                obs.escape_whole_origin(&existing);
            }
        }
        state.unshared_queries.remove(var);
    }

    fn invalidate_self_write(
        &self,
        target: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        obs: Option<&mut FlowObservations>,
    ) {
        let Some((self_base, write_target)) = classify_self_write_target(body, target) else {
            return;
        };
        let may_be_self = match body.expr_idx(self_base) {
            Expr::New { .. } | Expr::Literal(_) => false,
            _ => self
                .infer
                .type_id_of_expr(ExprId::from_idx(self_base))
                .is_none_or(|ty| type_may_be_module_self(self.db, ty)),
        };
        if !may_be_self {
            return;
        }
        match write_target {
            SelfWriteTarget::Name(norm) => {
                let var = norm.as_str();
                if !self.local_only_vars.contains(var) {
                    state.vars.remove(var);
                    state.query_texts.remove(var);
                    if state.must_queries.remove(var) || self.query_typed_vars.contains(var) {
                        state.possibly_rebound.insert(var.to_owned());
                    }
                }
            }
            SelfWriteTarget::AnyDynamic => {
                self.escape_vars(state, self.escaping_module_vars, obs);
                for (var, val) in &state.vars {
                    if self.escaping_module_vars.contains(var) {
                        state.escaped_lits.union_in_place(&val.whole_lits);
                    }
                }
                for (var, val) in &state.query_texts {
                    if self.escaping_module_vars.contains(var) {
                        state.escaped_lits.union_in_place(&val.whole_lits);
                    }
                }
                state.vars.retain(|v, _| self.local_only_vars.contains(v));
                state.query_texts.retain(|v, _| self.local_only_vars.contains(v));
                state.must_queries.retain(|v| self.local_only_vars.contains(v));
                state.module_vars_rebound = true;
            }
        }
    }

    fn escape_expr(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        assign_ctx: AssignRewriteCtx<'_>,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let val = self.eval_expr(
            expr,
            state,
            body,
            EvalUse::AliasQuery,
            assign_ctx.without_flow(),
            obs.as_deref_mut(),
        );
        state.escaped_lits.union_in_place(&val.text.whole_lits);
        state.escaped_lits.union_in_place(&val.query_text.whole_lits);
        if let Some(obs) = obs {
            obs.escape_val(&val);
            obs.escape_whole_val(&val);
        }
        val
    }

    fn escape_call_arg(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        assign_ctx: AssignRewriteCtx<'_>,
        allow_flow_rewrite: bool,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let eval_ctx = if allow_flow_rewrite { assign_ctx } else { assign_ctx.without_flow() };
        let val =
            self.eval_expr(expr, state, body, EvalUse::AliasQuery, eval_ctx, obs.as_deref_mut());
        let skip = allow_flow_rewrite.then_some(assign_ctx.flow_lits).flatten();
        state.escaped_lits.union_in_place(&val.query_text.whole_lits);
        for lit_idx in val.text.whole_lits.iter() {
            let pure_target_read = skip.is_some_and(|s| s.contains(lit_idx))
                && !val.non_target_whole_lits.contains(lit_idx);
            if !pure_target_read {
                state.escaped_lits.insert(lit_idx);
            }
        }
        if let Some(obs) = obs {
            obs.mark_modified_used(&val.text.modified_lits);
            obs.escape_val(&val);
            obs.escape_whole_origin(&val.query_text);
            for lit_idx in val.text.whole_lits.iter() {
                let pure_target_read = skip.is_some_and(|s| s.contains(lit_idx))
                    && !val.non_target_whole_lits.contains(lit_idx);
                if !pure_target_read
                    && (!val.text.rewritten_branch_lits.contains(lit_idx)
                        || val.non_target_whole_lits.contains(lit_idx))
                {
                    obs.unrewritten_escaped_lits.insert(lit_idx);
                }
            }
        }
        val
    }

    fn step_root_expr(
        &self,
        expr_id: ExprId,
        state: &mut OriginState,
        body: &Body,
        escape_result: bool,
        mut obs: Option<&mut FlowObservations>,
    ) {
        let expr = ExprIdx::from_raw(expr_id.into_raw());
        let use_kind = if escape_result { EvalUse::AliasQuery } else { EvalUse::Discard };
        let val = self.eval_expr(
            expr,
            state,
            body,
            use_kind,
            AssignRewriteCtx::default(),
            obs.as_deref_mut(),
        );
        if escape_result {
            state.escaped_lits.union_in_place(&val.text.whole_lits);
            state.escaped_lits.union_in_place(&val.query_text.whole_lits);
            if let Some(obs) = obs {
                obs.escape_val(&val);
                obs.escape_whole_val(&val);
            }
        }
    }

    fn step_stmt(
        &self,
        stmt_raw: RawIdx,
        state: &mut OriginState,
        body: &Body,
        mut exceptional: Option<&mut Reach>,
        mut obs: Option<&mut FlowObservations>,
    ) {
        let stmt_idx = StmtIdx::from_raw(stmt_raw);
        match body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, value } => {
                let (pre_lits, owned_target) = self.pre_assign_lits(*target, state, body);
                let assign_target = owned_target.as_ref().map(OwnedAssignTarget::as_ref);
                let byref_target = assign_target.filter(|t| self.byref_params.contains(t.var()));
                let assign_ctx = AssignRewriteCtx {
                    target: assign_target,
                    flow_lits: (!pre_lits.is_empty()).then_some(&pre_lits),
                    byref_target,
                };
                let mut rhs = self.eval_expr(
                    *value,
                    state,
                    body,
                    EvalUse::AliasQuery,
                    assign_ctx,
                    obs.as_deref_mut(),
                );
                if !pre_lits.is_empty() && !rhs.text.modified_lits.is_empty() {
                    let mut just_self_rewritten = BitSet::default();
                    for lit_idx in pre_lits.iter() {
                        if rhs.text.modified_lits.contains(lit_idx) {
                            just_self_rewritten.insert(lit_idx);
                        }
                    }
                    rhs.text.rewritten_branch_lits.union_in_place(&just_self_rewritten);
                    if let Some(obs) = obs.as_deref_mut() {
                        obs.mark_self_rewritten(&just_self_rewritten);
                    }
                }
                if let Some(exc) = exceptional.as_deref_mut() {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
                match body.expr_idx(*target) {
                    Expr::Path(name) => {
                        let dst_var = fold_lower_per_char(name.as_str());
                        let src_path = match body.expr_idx(*value) {
                            Expr::Path(src) => Some(fold_lower_per_char(src.as_str())),
                            _ => None,
                        };
                        if src_path.as_deref() == Some(dst_var.as_str()) {
                            return;
                        }
                        let dead_after = !self.exit_escaping_vars.contains(&dst_var)
                            && self.dead_after_assign_stmts.contains(&StmtId::from_raw(stmt_raw));
                        let keep_dst = !dead_after && self.is_tracked_local(&dst_var);
                        let rhs_is_query =
                            rhs.is_query || self.is_query_receiver(*value, state, body);

                        if let Some(src_var) = src_path {
                            let src_has_query = rhs_is_query
                                || state.query_texts.contains_key(&src_var)
                                || state.unshared_queries.contains(&src_var);
                            state.kill_var(&dst_var);
                            if src_has_query {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                                state.escaped_lits.union_in_place(&rhs.query_text.whole_lits);
                                if let Some(obs) = obs.as_deref_mut() {
                                    obs.escape_origin(&rhs.query_text);
                                    obs.escape_whole_origin(&rhs.query_text);
                                }
                            }
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                if rhs_is_query {
                                    state.must_queries.insert(dst_var);
                                } else if self.query_typed_vars.contains(&dst_var) {
                                    state.assigned_non_query.insert(dst_var);
                                }
                            } else if !rhs_is_query && self.query_typed_vars.contains(&dst_var) {
                                state.assigned_non_query.insert(dst_var);
                            }
                            return;
                        }

                        state.kill_var(&dst_var);
                        if rhs.is_fresh_query && !self.escaping_module_vars.contains(&dst_var) {
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                state.must_queries.insert(dst_var.clone());
                                state.unshared_queries.insert(dst_var.clone());
                                state.set_query_text(dst_var, rhs.query_text);
                            } else {
                                state.escaped_lits.union_in_place(&rhs.query_text.whole_lits);
                                if let Some(obs) = obs {
                                    obs.escape_origin(&rhs.query_text);
                                    obs.escape_whole_origin(&rhs.query_text);
                                }
                            }
                        } else {
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                if rhs_is_query {
                                    state.must_queries.insert(dst_var);
                                } else if self.query_typed_vars.contains(&dst_var) {
                                    state.assigned_non_query.insert(dst_var);
                                }
                            } else if !rhs_is_query && self.query_typed_vars.contains(&dst_var) {
                                state.assigned_non_query.insert(dst_var);
                            }
                            if !rhs.query_text.spans.is_empty()
                                || !rhs.query_text.whole_lits.is_empty()
                            {
                                state.escaped_lits.union_in_place(&rhs.query_text.whole_lits);
                                if let Some(obs) = obs {
                                    obs.escape_origin(&rhs.query_text);
                                    obs.escape_whole_origin(&rhs.query_text);
                                }
                            }
                        }
                    }
                    Expr::Field { base, field } => {
                        if let Some(AssignTarget::QueryText(q_var)) = byref_target {
                            if !self.is_unshared_query(q_var, state) {
                                state.query_texts.remove(q_var);
                            }
                        }
                        let is_query = is_any_of(field, &["Текст", "Text"])
                            && self.is_query_receiver(*base, state, body);
                        if is_query {
                            if let Some(obs) = obs.as_deref_mut() {
                                obs.mark_attested(&rhs.text.spans);
                                obs.mark_modified_used(&rhs.text.modified_lits);
                            }
                            if let Expr::Path(q_name) = body.expr_idx(*base) {
                                let q_var = fold_lower_per_char(q_name.as_str());
                                if self.is_unshared_query(&q_var, state) {
                                    state.set_query_text(q_var, rhs.text);
                                    if !rhs.query_text.spans.is_empty()
                                        || !rhs.query_text.whole_lits.is_empty()
                                    {
                                        state
                                            .escaped_lits
                                            .union_in_place(&rhs.query_text.whole_lits);
                                        if let Some(obs) = obs {
                                            obs.escape_origin(&rhs.query_text);
                                            obs.escape_whole_origin(&rhs.query_text);
                                        }
                                    }
                                    return;
                                }
                            }
                        }
                        self.escape_untracked_target(*base, state, body, obs.as_deref_mut());
                        self.invalidate_self_write(*target, state, body, obs.as_deref_mut());
                        if let Expr::Path(src) = body.expr_idx(*value) {
                            let src_var = fold_lower_per_char(src.as_str());
                            if rhs.is_query
                                || self.is_query_receiver(*value, state, body)
                                || state.query_texts.contains_key(&src_var)
                            {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                            }
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&rhs);
                            obs.escape_whole_val(&rhs);
                        }
                        state.escaped_lits.union_in_place(&rhs.query_text.whole_lits);
                        state.escaped_lits.union_in_place(&rhs.text.whole_lits);
                    }
                    _ => {
                        self.escape_untracked_target(*target, state, body, obs.as_deref_mut());
                        self.invalidate_self_write(*target, state, body, obs.as_deref_mut());
                        if let Expr::Path(src) = body.expr_idx(*value) {
                            let src_var = fold_lower_per_char(src.as_str());
                            if rhs.is_query
                                || self.is_query_receiver(*value, state, body)
                                || state.query_texts.contains_key(&src_var)
                            {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                            }
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&rhs);
                            obs.escape_whole_val(&rhs);
                        }
                        state.escaped_lits.union_in_place(&rhs.query_text.whole_lits);
                        state.escaped_lits.union_in_place(&rhs.text.whole_lits);
                    }
                }
            }
            Stmt::Expr(expr) => {
                let _ = self.eval_expr(
                    *expr,
                    state,
                    body,
                    EvalUse::Discard,
                    AssignRewriteCtx::default(),
                    obs,
                );
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    let _ = self.escape_expr(*expr, state, body, AssignRewriteCtx::default(), obs);
                }
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::Execute { expr } => {
                let _ = self.escape_expr(
                    *expr,
                    state,
                    body,
                    AssignRewriteCtx::default(),
                    obs.as_deref_mut(),
                );
                self.escape_all_scope_vars(state, obs);
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                let _ = self.escape_expr(
                    *event,
                    state,
                    body,
                    AssignRewriteCtx::default(),
                    obs.as_deref_mut(),
                );
                let _ = self.escape_expr(*handler, state, body, AssignRewriteCtx::default(), obs);
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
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
    }

    fn escape_untracked_target(
        &self,
        target: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        mut obs: Option<&mut FlowObservations>,
    ) {
        match body.expr_idx(target) {
            Expr::Index { base, index } => {
                self.escape_untracked_target(*base, state, body, obs.as_deref_mut());
                let _ = self.escape_expr(*index, state, body, AssignRewriteCtx::default(), obs);
            }
            Expr::Field { base, .. } => {
                self.escape_untracked_target(*base, state, body, obs);
            }
            Expr::Path(_) => {}
            _ => {
                let _ = self.escape_expr(target, state, body, AssignRewriteCtx::default(), obs);
            }
        }
    }

    fn eval_expr(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        assign_ctx: AssignRewriteCtx<'_>,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let expr_id = ExprId::from_idx(expr);
        if body.is_torn_expression(expr_id) {
            self.escape_all_scope_vars(state, obs.as_deref_mut());
            if let Some(&(lit_idx, ref range)) = self.lit_meta.get(&expr_id) {
                state.escaped_lits.insert(lit_idx);
                if let Some(obs) = obs {
                    obs.mark_evaluated(range.clone());
                    let mut set = BitSet::default();
                    for idx in range.clone() {
                        set.insert(idx);
                    }
                    obs.escape(&set);
                }
            }
            return AbsVal::default();
        }
        if let Some(&(lit_idx, ref range)) = self.lit_meta.get(&expr_id) {
            if let Some(obs) = obs {
                obs.mark_evaluated(range.clone());
            }
            let mut spans = BitSet::default();
            for item_idx in range.clone() {
                spans.insert(item_idx);
            }
            let mut whole_lits = BitSet::default();
            whole_lits.insert(lit_idx);
            let raw_text = match body.expr_idx(expr) {
                Expr::Literal(Literal::String(raw)) => raw.as_str(),
                _ => self.lit_query_texts[lit_idx],
            };
            let mut non_verbatim_lits = BitSet::default();
            if raw_text != self.lit_query_texts[lit_idx] {
                non_verbatim_lits.insert(lit_idx);
            }
            let const_str = (raw_text.len() <= MAX_CONST_STR_BYTES).then(|| Arc::from(raw_text));
            return AbsVal {
                text: LitOrigin {
                    spans,
                    templated: BitSet::default(),
                    whole_lits: whole_lits.clone(),
                    modified_lits: BitSet::default(),
                    non_verbatim_lits,
                    rewritten_branch_lits: BitSet::default(),
                    const_str,
                    must_string: true,
                    may_be_empty: raw_text.is_empty(),
                },
                non_target_whole_lits: whole_lits,
                ..AbsVal::default()
            };
        }

        match body.expr_idx(expr) {
            Expr::Literal(Literal::String(s)) => AbsVal::from_text(LitOrigin::const_only(s)),
            Expr::Path(name) => {
                let var = fold_lower_per_char(name.as_str());
                let mut val = state.read_var(&var);
                if assign_ctx.target != Some(AssignTarget::Var(var.as_str())) {
                    val.non_target_whole_lits = val.text.whole_lits.clone();
                }
                val
            }
            Expr::Field { base, field } => {
                if let Expr::Path(p) = body.expr_idx(*base) {
                    if is_any_of(p, &["Символы", "Chars"]) {
                        if is_any_of(field, &["ПС", "LF"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\n"));
                        }
                        if is_any_of(field, &["ВК", "CR"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\r"));
                        }
                        if is_any_of(field, &["Таб", "Tab"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\t"));
                        }
                    }
                }
                if is_any_of(field, &["Текст", "Text"]) {
                    if let Expr::Path(q_name) = body.expr_idx(*base) {
                        let q_var = fold_lower_per_char(q_name.as_str());
                        let is_target_q =
                            assign_ctx.target == Some(AssignTarget::QueryText(q_var.as_str()));
                        let is_query = self.is_query_receiver(*base, state, body);
                        if is_query || (is_target_q && state.query_texts.contains_key(&q_var)) {
                            let origin = if self.is_unshared_query(&q_var, state) || is_target_q {
                                state.query_texts.get(&q_var).cloned().unwrap_or_default()
                            } else {
                                self.eval_expr(
                                    *base,
                                    state,
                                    body,
                                    EvalUse::ReadValue,
                                    assign_ctx.without_flow(),
                                    obs.as_deref_mut(),
                                )
                                .query_text
                            };
                            let mut out = AbsVal::from_text(origin);
                            if !is_target_q {
                                out.non_target_whole_lits = out.text.whole_lits.clone();
                            }
                            return out;
                        }
                    } else {
                        let base_val = self.eval_expr(
                            *base,
                            state,
                            body,
                            EvalUse::ReadValue,
                            assign_ctx.without_flow(),
                            obs.as_deref_mut(),
                        );
                        if self.is_query_receiver(*base, state, body) || base_val.is_query {
                            let mut out = AbsVal::from_text(base_val.query_text);
                            out.non_target_whole_lits = out.text.whole_lits.clone();
                            return out;
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&base_val);
                            obs.escape_whole_val(&base_val);
                        }
                        state.escaped_lits.union_in_place(&base_val.text.whole_lits);
                        state.escaped_lits.union_in_place(&base_val.query_text.whole_lits);
                        return AbsVal::default();
                    }
                }
                let is_byref_query_target = matches!(
                    (assign_ctx.byref_target, body.expr_idx(*base)),
                    (Some(AssignTarget::QueryText(q)), Expr::Path(p))
                        if fold_lower_per_char(p.as_str()) == q
                );
                if (self.is_query_receiver(*base, state, body) || is_byref_query_target)
                    && is_any_of(
                        field,
                        &[
                            "Параметры",
                            "Parameters",
                            "МенеджерВременныхТаблиц",
                            "TempTablesManager",
                        ],
                    )
                {
                    if !matches!(body.expr_idx(*base), Expr::Path(_)) {
                        let _ = self.eval_expr(
                            *base,
                            state,
                            body,
                            EvalUse::ReadValue,
                            assign_ctx.without_flow(),
                            obs,
                        );
                    }
                    return AbsVal::default();
                }
                if use_kind != EvalUse::Discard {
                    if let Some((self_base, SelfWriteTarget::Name(norm))) =
                        classify_self_write_target(body, expr)
                    {
                        if matches!(
                            body.expr_idx(self_base),
                            Expr::Path(p) if is_any_of(p, &["ЭтотОбъект", "ThisObject"])
                        ) && !self.local_only_vars.contains(norm.as_str())
                            && self.escaping_module_vars.contains(norm.as_str())
                        {
                            let mut val = state.read_var(norm.as_str());
                            val.non_target_whole_lits = val.text.whole_lits.clone();
                            return val;
                        }
                    }
                }
                let _ = self.escape_expr(*base, state, body, assign_ctx, obs);
                AbsVal::default()
            }
            Expr::Index { base, index } => {
                if use_kind != EvalUse::Discard {
                    if let Some((self_base, SelfWriteTarget::Name(norm))) =
                        classify_self_write_target(body, expr)
                    {
                        if matches!(
                            body.expr_idx(self_base),
                            Expr::Path(p) if is_any_of(p, &["ЭтотОбъект", "ThisObject"])
                        ) && !self.local_only_vars.contains(norm.as_str())
                            && self.escaping_module_vars.contains(norm.as_str())
                        {
                            let _ = self.eval_expr(
                                *index,
                                state,
                                body,
                                EvalUse::ReadValue,
                                assign_ctx.without_flow(),
                                obs.as_deref_mut(),
                            );
                            let mut val = state.read_var(norm.as_str());
                            val.non_target_whole_lits = val.text.whole_lits.clone();
                            return val;
                        }
                    }
                }
                let _ = self.escape_expr(*base, state, body, assign_ctx, obs.as_deref_mut());
                let _ = self.escape_expr(*index, state, body, assign_ctx, obs);
                AbsVal::default()
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                let _ = self.eval_expr(
                    *condition,
                    state,
                    body,
                    EvalUse::Discard,
                    assign_ctx.without_flow(),
                    obs.as_deref_mut(),
                );
                let eval_arm =
                    |arm: ExprIdx, st: &mut OriginState, mut obs: Option<&mut FlowObservations>| {
                        let out =
                            self.eval_expr(arm, st, body, use_kind, assign_ctx, obs.as_deref_mut());
                        if use_kind == EvalUse::AliasQuery {
                            if let Expr::Path(p) = body.expr_idx(arm) {
                                let v = fold_lower_per_char(p.as_str());
                                if self.is_query_receiver(arm, st, body)
                                    || st.query_texts.contains_key(&v)
                                {
                                    self.share_query_var(&v, st, obs);
                                }
                            }
                        }
                        out
                    };
                match body.expr_idx(*condition) {
                    Expr::Literal(Literal::Bool(true)) => eval_arm(*then_expr, state, obs),
                    Expr::Literal(Literal::Bool(false)) => eval_arm(*else_expr, state, obs),
                    _ => {
                        let mut else_st = state.clone();
                        let mut out = eval_arm(*then_expr, state, obs.as_deref_mut());
                        let other = eval_arm(*else_expr, &mut else_st, obs);
                        state.join_in_place(&else_st);
                        out.union_in_place(&other);
                        out
                    }
                }
            }
            Expr::BinaryOp { op: BinaryOp::Add, .. } => {
                // Flatten left-associated `+` chains iteratively to avoid deep recursion.
                let mut terms: Vec<ExprIdx> = Vec::new();
                let mut cur = expr;
                while let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = body.expr_idx(cur) {
                    if self.lit_meta.contains_key(&ExprId::from_idx(cur)) {
                        break;
                    }
                    terms.push(*rhs);
                    cur = *lhs;
                }
                terms.push(cur);
                terms.reverse();

                let mut vals: Vec<AbsVal> = Vec::with_capacity(terms.len());
                for &term in &terms {
                    vals.push(self.eval_expr(
                        term,
                        state,
                        body,
                        EvalUse::ReadValue,
                        assign_ctx,
                        obs.as_deref_mut(),
                    ));
                }
                let definite_non_empty_count = vals
                    .iter()
                    .filter(|v| v.text.const_str.as_deref() != Some("") && !v.text.may_be_empty)
                    .count();
                let possible_non_empty_count =
                    vals.iter().filter(|v| v.text.const_str.as_deref() != Some("")).count();
                let mut spans = BitSet::default();
                let mut templated = BitSet::default();
                let mut whole_lits = BitSet::default();
                let mut non_target_whole_lits = BitSet::default();
                let mut modified_lits = BitSet::default();
                let mut non_verbatim_lits = BitSet::default();
                let mut rewritten_branch_lits = BitSet::default();
                let mut must_string = true;
                let mut may_be_empty = true;
                let mut const_acc: Option<String> = Some(String::new());
                for (&term, val) in terms.iter().zip(&vals) {
                    spans.union_in_place(&val.text.spans);
                    templated.union_in_place(&val.text.templated);
                    modified_lits.union_in_place(&val.text.modified_lits);
                    non_verbatim_lits.union_in_place(&val.text.non_verbatim_lits);
                    rewritten_branch_lits.union_in_place(&val.text.rewritten_branch_lits);
                    let this_is_definite_non_empty =
                        val.text.const_str.as_deref() != Some("") && !val.text.may_be_empty;
                    let has_other_definite_non_empty =
                        definite_non_empty_count > usize::from(this_is_definite_non_empty);
                    let this_is_possible_non_empty = val.text.const_str.as_deref() != Some("");
                    let has_other_possible_non_empty =
                        possible_non_empty_count > usize::from(this_is_possible_non_empty);
                    let is_initial_literal = matches!(
                        body.expr_idx(term),
                        Expr::Literal(_) | Expr::BinaryOp { op: BinaryOp::Add, .. }
                    );
                    if has_other_possible_non_empty {
                        non_verbatim_lits.union_in_place(&val.text.whole_lits);
                    }
                    if has_other_possible_non_empty && !is_initial_literal {
                        modified_lits.union_in_place(&val.text.whole_lits);
                    }
                    if !has_other_definite_non_empty || is_initial_literal {
                        whole_lits.union_in_place(&val.text.whole_lits);
                        non_target_whole_lits.union_in_place(&val.non_target_whole_lits);
                    }
                    must_string &= val.text.must_string;
                    may_be_empty &=
                        val.text.const_str.as_deref() == Some("") || val.text.may_be_empty;
                    if let (Some(buf), Some(part)) = (const_acc.as_mut(), &val.text.const_str) {
                        if buf.len().saturating_add(part.len()) <= MAX_CONST_STR_BYTES {
                            buf.push_str(part);
                        } else {
                            const_acc = None;
                        }
                    } else {
                        const_acc = None;
                    }
                }
                AbsVal {
                    text: LitOrigin {
                        spans,
                        templated,
                        whole_lits,
                        modified_lits,
                        non_verbatim_lits,
                        rewritten_branch_lits,
                        const_str: const_acc.map(Arc::from),
                        must_string,
                        may_be_empty,
                    },
                    non_target_whole_lits,
                    ..AbsVal::default()
                }
            }
            Expr::BinaryOp { op: op @ (BinaryOp::And | BinaryOp::Or), lhs, rhs } => {
                let _ = self.eval_expr(
                    *lhs,
                    state,
                    body,
                    EvalUse::Discard,
                    assign_ctx.without_flow(),
                    obs.as_deref_mut(),
                );
                let short_circuit = matches!(
                    (op, body.expr_idx(*lhs)),
                    (BinaryOp::And, Expr::Literal(Literal::Bool(false)))
                        | (BinaryOp::Or, Expr::Literal(Literal::Bool(true)))
                );
                if !short_circuit {
                    let _ = self.eval_expr(
                        *rhs,
                        state,
                        body,
                        EvalUse::Discard,
                        assign_ctx.without_flow(),
                        obs,
                    );
                }
                AbsVal::default()
            }
            Expr::BinaryOp { lhs, rhs, .. } => {
                let _ = self.eval_expr(
                    *lhs,
                    state,
                    body,
                    EvalUse::Discard,
                    assign_ctx.without_flow(),
                    obs.as_deref_mut(),
                );
                let _ = self.eval_expr(
                    *rhs,
                    state,
                    body,
                    EvalUse::Discard,
                    assign_ctx.without_flow(),
                    obs,
                );
                AbsVal::default()
            }
            Expr::UnaryOp { expr: inner, .. } | Expr::Await { expr: inner } => {
                let _ = self.eval_expr(
                    *inner,
                    state,
                    body,
                    EvalUse::Discard,
                    assign_ctx.without_flow(),
                    obs,
                );
                AbsVal::default()
            }
            Expr::Array(items) => {
                for &item in items.iter() {
                    let _ = self.escape_expr(item, state, body, assign_ctx, obs.as_deref_mut());
                    self.share_query_if_path(item, state, body, obs.as_deref_mut());
                }
                AbsVal::default()
            }
            Expr::New { .. } => {
                if let Some((text_arg, other_args)) =
                    query_constructor_args(self.db, self.infer, body, expr)
                {
                    let src = text_arg
                        .map(|arg| {
                            self.eval_expr(
                                arg,
                                state,
                                body,
                                EvalUse::ReadValue,
                                assign_ctx.without_flow(),
                                obs.as_deref_mut(),
                            )
                        })
                        .unwrap_or_default();
                    for &arg in &other_args {
                        let _ = self.escape_expr(arg, state, body, assign_ctx, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                    if use_kind == EvalUse::Discard {
                        state.escaped_lits.union_in_place(&src.text.whole_lits);
                    }
                    if let Some(obs) = obs {
                        obs.mark_attested(&src.text.spans);
                        obs.mark_modified_used(&src.text.modified_lits);
                        if use_kind == EvalUse::Discard {
                            obs.escape_origin(&src.text);
                            obs.escape_whole_origin(&src.text);
                        }
                    }
                    return AbsVal::from_fresh_query(src.text);
                }
                if let Expr::New { args, .. } = body.expr_idx(expr) {
                    for &arg in args.iter() {
                        let _ = self.escape_expr(arg, state, body, assign_ctx, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                }
                AbsVal::default()
            }
            Expr::Call { .. } | Expr::MethodCall { .. } => {
                self.eval_call(expr, state, body, use_kind, assign_ctx, obs)
            }
            Expr::Missing | Expr::Literal(_) => AbsVal::default(),
        }
    }

    fn share_query_if_path(
        &self,
        arg: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        obs: Option<&mut FlowObservations>,
    ) {
        if let Expr::Path(name) = body.expr_idx(arg) {
            let var = fold_lower_per_char(name.as_str());
            self.share_query_var(&var, state, obs);
        }
    }

    fn apply_arg_post_call(
        &self,
        arg: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        can_rebind_byref: bool,
        assign_target: Option<AssignTarget<'_>>,
        obs: Option<&mut FlowObservations>,
    ) {
        let Expr::Path(name) = body.expr_idx(arg) else {
            return;
        };
        let var = fold_lower_per_char(name.as_str());
        self.share_query_var(&var, state, obs);
        let rebind = self.arg_rebinding.get(&ExprId::from_idx(arg)).copied();
        if can_rebind_byref && rebind != Some(Rebinding::Cannot) {
            if assign_target == Some(AssignTarget::Var(var.as_str())) {
                if let Some(val) = state.vars.get_mut(&var) {
                    if !val.strip_for_invalidation() {
                        state.vars.remove(&var);
                    }
                }
            } else {
                state.vars.remove(&var);
            }
            if state.must_queries.remove(&var) || self.query_typed_vars.contains(&var) {
                state.possibly_rebound.insert(var);
            }
        }
    }

    fn eval_call(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        assign_ctx: AssignRewriteCtx<'_>,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let call_expr = body.expr_idx(expr);
        let is_resolved_builtin = self.is_resolved_builtin_call(expr, body);

        if is_resolved_builtin {
            if let Expr::Call { callee, args } = call_expr {
                if let Expr::Path(name) = body.expr_idx(*callee) {
                    if is_any_of(name, &["СтрЗаменить", "StrReplace"]) {
                        return self.eval_str_replace(args, state, body, use_kind, assign_ctx, obs);
                    }
                    if is_any_of(name, &["СтрШаблон", "StrTemplate"]) {
                        return self
                            .eval_str_template(args, state, body, use_kind, assign_ctx, obs);
                    }
                    if args.len() == 1
                        && is_any_of(
                            name,
                            &[
                                "ВРег",
                                "Upper",
                                "НРег",
                                "Lower",
                                "СокрЛ",
                                "TrimL",
                                "СокрП",
                                "TrimR",
                                "СокрЛП",
                                "TrimAll",
                            ],
                        )
                    {
                        let src = self.eval_expr(
                            args[0],
                            state,
                            body,
                            EvalUse::ReadValue,
                            assign_ctx,
                            obs,
                        );
                        if use_kind == EvalUse::Discard {
                            return AbsVal::default();
                        }
                        let const_str = src.text.const_str.as_deref().map(|s| {
                            use stdx::case::CaseExt as _;
                            let folded = if is_any_of(name, &["ВРег", "Upper"]) {
                                s.fold_upper()
                            } else if is_any_of(name, &["НРег", "Lower"]) {
                                s.fold_lower()
                            } else if is_any_of(name, &["СокрЛ", "TrimL"]) {
                                s.trim_start().to_owned()
                            } else if is_any_of(name, &["СокрП", "TrimR"]) {
                                s.trim_end().to_owned()
                            } else {
                                s.trim().to_owned()
                            };
                            Arc::from(folded)
                        });
                        let mut non_verbatim_lits = src.text.non_verbatim_lits;
                        non_verbatim_lits.union_in_place(&src.text.whole_lits);
                        return AbsVal {
                            text: LitOrigin {
                                spans: src.text.spans,
                                templated: src.text.templated,
                                whole_lits: src.text.whole_lits,
                                modified_lits: src.text.modified_lits,
                                non_verbatim_lits,
                                rewritten_branch_lits: src.text.rewritten_branch_lits,
                                may_be_empty: const_str.as_deref() == Some("")
                                    || src.text.may_be_empty,
                                const_str,
                                must_string: true,
                            },
                            non_target_whole_lits: src.non_target_whole_lits,
                            ..AbsVal::default()
                        };
                    }
                    if matches!(args.len(), 2..=3)
                        && is_any_of(name, &["Лев", "Left", "Прав", "Right", "Сред", "Mid"])
                    {
                        let src = self.eval_expr(
                            args[0],
                            state,
                            body,
                            EvalUse::ReadValue,
                            assign_ctx,
                            obs.as_deref_mut(),
                        );
                        for &arg in &args[1..] {
                            let _ = self.eval_expr(
                                arg,
                                state,
                                body,
                                EvalUse::ReadValue,
                                assign_ctx.without_flow(),
                                obs.as_deref_mut(),
                            );
                        }
                        state.escaped_lits.union_in_place(&src.query_text.whole_lits);
                        if let Some(obs) = obs {
                            obs.escape_val(&src);
                            obs.escape_whole_origin(&src.query_text);
                        }
                        if use_kind == EvalUse::Discard {
                            return AbsVal::default();
                        }
                        let mut whole_lits = BitSet::default();
                        let mut non_target_whole_lits = BitSet::default();
                        let mut modified_lits = src.text.modified_lits;
                        for lit_idx in src.text.whole_lits.iter() {
                            if assign_ctx.flow_lits.is_some_and(|s| s.contains(lit_idx))
                                && !src.non_target_whole_lits.contains(lit_idx)
                            {
                                modified_lits.insert(lit_idx);
                            } else {
                                whole_lits.insert(lit_idx);
                                non_target_whole_lits.insert(lit_idx);
                            }
                        }
                        return AbsVal {
                            text: LitOrigin {
                                spans: BitSet::default(),
                                templated: BitSet::default(),
                                whole_lits,
                                modified_lits,
                                non_verbatim_lits: BitSet::default(),
                                rewritten_branch_lits: src.text.rewritten_branch_lits,
                                const_str: None,
                                must_string: true,
                                may_be_empty: false,
                            },
                            non_target_whole_lits,
                            ..AbsVal::default()
                        };
                    }
                    if args.len() == 1 && is_any_of(name, &["Строка", "String"]) {
                        let arg_val = self.eval_expr(
                            args[0],
                            state,
                            body,
                            EvalUse::ReadValue,
                            assign_ctx,
                            obs.as_deref_mut(),
                        );
                        if arg_val.text.must_string {
                            state.escaped_lits.union_in_place(&arg_val.query_text.whole_lits);
                            if let Some(obs) = obs {
                                obs.escape_origin(&arg_val.query_text);
                                obs.escape_whole_origin(&arg_val.query_text);
                            }
                            return if use_kind == EvalUse::Discard {
                                AbsVal::default()
                            } else {
                                AbsVal {
                                    text: arg_val.text,
                                    non_target_whole_lits: arg_val.non_target_whole_lits,
                                    ..AbsVal::default()
                                }
                            };
                        }
                        let skip_byref_target_text = assign_ctx.byref_target.is_some()
                            && arg_val.non_target_whole_lits.is_empty();
                        if !skip_byref_target_text {
                            state.escaped_lits.union_in_place(&arg_val.text.whole_lits);
                        }
                        state.escaped_lits.union_in_place(&arg_val.query_text.whole_lits);
                        if let Some(obs) = obs.as_deref_mut() {
                            obs.escape_val(&arg_val);
                            obs.escape_whole_origin(&arg_val.query_text);
                            if !skip_byref_target_text {
                                obs.escape_whole_origin(&arg_val.text);
                            }
                        }
                        self.share_query_if_path(args[0], state, body, obs);
                        if use_kind != EvalUse::Discard && !arg_val.text.modified_lits.is_empty() {
                            return AbsVal::from_text(LitOrigin {
                                modified_lits: arg_val.text.modified_lits,
                                rewritten_branch_lits: arg_val.text.rewritten_branch_lits,
                                must_string: true,
                                ..Default::default()
                            });
                        }
                        return AbsVal::default();
                    }
                    if is_any_of(
                        name,
                        &[
                            "СтрДлина",
                            "StrLen",
                            "СтрНайти",
                            "StrFind",
                            "Найти",
                            "Find",
                            "СтрНачинаетсяС",
                            "StrStartsWith",
                            "СтрЗаканчиваетсяНа",
                            "StrEndsWith",
                            "СтрЧислоВхождений",
                            "StrOccurrenceCount",
                            "СтрЧислоСтрок",
                            "StrLineCount",
                            "СтрСравнить",
                            "StrCompare",
                            "ПустаяСтрока",
                            "IsBlankString",
                            "КодСимвола",
                            "CharCode",
                            "ТипЗнч",
                            "TypeOf",
                        ],
                    ) {
                        for &arg in args.iter() {
                            let _ = self.eval_expr(
                                arg,
                                state,
                                body,
                                EvalUse::ReadValue,
                                assign_ctx.without_flow(),
                                obs.as_deref_mut(),
                            );
                        }
                        return AbsVal::default();
                    }
                }
            }
        }

        if let Some((receiver, method, args)) = as_method_call(body, call_expr) {
            let receiver_is_query = self.is_query_receiver(receiver, state, body);
            let is_set_param_name = is_any_of(method, &["УстановитьПараметр", "SetParameter"]);
            if is_set_param_name && receiver_is_query {
                if !matches!(body.expr_idx(receiver), Expr::Path(_)) {
                    let _ = self.eval_expr(
                        receiver,
                        state,
                        body,
                        EvalUse::ReadValue,
                        assign_ctx.without_flow(),
                        obs.as_deref_mut(),
                    );
                }
                for &arg in args.iter() {
                    let _ = self.escape_expr(arg, state, body, assign_ctx, obs.as_deref_mut());
                    self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                }
                return AbsVal::default();
            }
            if let Expr::Field { base, field } = body.expr_idx(receiver) {
                if is_any_of(field, &["Параметры", "Parameters"])
                    && self.is_query_receiver(*base, state, body)
                {
                    if !matches!(body.expr_idx(*base), Expr::Path(_)) {
                        let _ = self.eval_expr(
                            *base,
                            state,
                            body,
                            EvalUse::Discard,
                            assign_ctx.without_flow(),
                            obs.as_deref_mut(),
                        );
                    }
                    for &arg in args.iter() {
                        let _ = self.escape_expr(arg, state, body, assign_ctx, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                    return AbsVal::default();
                }
            }
            let allow_flow = use_kind != EvalUse::Discard;
            let mut call_modified_lits = BitSet::default();
            let recv_val = self.escape_expr(receiver, state, body, assign_ctx, obs.as_deref_mut());
            call_modified_lits.union_in_place(&recv_val.text.whole_lits);
            call_modified_lits.union_in_place(&recv_val.text.modified_lits);
            for &arg in args.iter() {
                let arg_val = self.escape_call_arg(
                    arg,
                    state,
                    body,
                    assign_ctx,
                    allow_flow,
                    obs.as_deref_mut(),
                );
                call_modified_lits.union_in_place(&arg_val.text.whole_lits);
                call_modified_lits.union_in_place(&arg_val.text.modified_lits);
            }
            self.share_query_if_path(receiver, state, body, obs.as_deref_mut());
            for &arg in args.iter() {
                self.apply_arg_post_call(
                    arg,
                    state,
                    body,
                    true,
                    assign_ctx.target,
                    obs.as_deref_mut(),
                );
            }
            self.invalidate_module_vars_on_call(state, assign_ctx.byref_target, obs);
            if use_kind != EvalUse::Discard && !call_modified_lits.is_empty() {
                return AbsVal::from_text(LitOrigin {
                    modified_lits: call_modified_lits,
                    ..Default::default()
                });
            }
            return AbsVal::default();
        }

        if let Expr::Call { callee, args } = call_expr {
            let is_eval = is_resolved_builtin
                && matches!(
                    body.expr_idx(*callee),
                    Expr::Path(name) if is_any_of(name, &["Вычислить", "Eval"])
                );
            if !matches!(body.expr_idx(*callee), Expr::Path(_)) {
                let _ = self.escape_expr(*callee, state, body, assign_ctx, obs.as_deref_mut());
            }
            let allow_flow = !is_eval && use_kind != EvalUse::Discard;
            let mut call_modified_lits = BitSet::default();
            for &arg in args.iter() {
                let arg_val = self.escape_call_arg(
                    arg,
                    state,
                    body,
                    assign_ctx,
                    allow_flow,
                    obs.as_deref_mut(),
                );
                call_modified_lits.union_in_place(&arg_val.text.whole_lits);
                call_modified_lits.union_in_place(&arg_val.text.modified_lits);
            }
            for &arg in args.iter() {
                self.apply_arg_post_call(
                    arg,
                    state,
                    body,
                    !is_resolved_builtin,
                    assign_ctx.target,
                    obs.as_deref_mut(),
                );
            }
            if is_eval {
                self.escape_all_scope_vars(state, obs);
            } else if !is_resolved_builtin {
                self.invalidate_module_vars_on_call(state, assign_ctx.byref_target, obs);
            }
            if use_kind != EvalUse::Discard && !call_modified_lits.is_empty() {
                return AbsVal::from_text(LitOrigin {
                    modified_lits: call_modified_lits,
                    ..Default::default()
                });
            }
        }
        AbsVal::default()
    }

    fn eval_str_replace(
        &self,
        args: &[ExprIdx],
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        assign_ctx: AssignRewriteCtx<'_>,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let src = args
            .first()
            .map(|&a| {
                self.eval_expr(a, state, body, EvalUse::ReadValue, assign_ctx, obs.as_deref_mut())
            })
            .unwrap_or_default();
        let search_arg = args.get(1).map(|&a| {
            let v = self.eval_expr(
                a,
                state,
                body,
                EvalUse::ReadValue,
                assign_ctx.without_flow(),
                obs.as_deref_mut(),
            );
            state.escaped_lits.union_in_place(&v.query_text.whole_lits);
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            v
        });
        let replace_arg = args.get(2).map(|&a| {
            let v = self.eval_expr(
                a,
                state,
                body,
                EvalUse::ReadValue,
                assign_ctx.without_flow(),
                obs.as_deref_mut(),
            );
            state.escaped_lits.union_in_place(&v.query_text.whole_lits);
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            v
        });
        for &extra in args.iter().skip(3) {
            let _ = self.escape_expr(extra, state, body, assign_ctx, obs.as_deref_mut());
        }
        if use_kind == EvalUse::Discard {
            return AbsVal::default();
        }
        if args.len() != 3 {
            return AbsVal {
                text: LitOrigin { must_string: false, ..src.text },
                non_target_whole_lits: src.non_target_whole_lits,
                ..AbsVal::default()
            };
        }

        let needle = search_arg.as_ref().and_then(|v| v.text.const_str.as_deref());
        let rep_exact = replace_arg.as_ref().and_then(|v| v.text.const_str.as_deref());
        let rep_has_lits = replace_arg
            .as_ref()
            .is_some_and(|v| !v.text.spans.is_empty() || !v.text.whole_lits.is_empty());
        let same_path_args = matches!(
            (body.expr_idx(args[1]), body.expr_idx(args[2])),
            (Expr::Path(a), Expr::Path(b)) if stdx::case::eq_ignore_case(a.as_str(), b.as_str())
        );

        // Fast no-op checks: empty search needle, identical needle and replacement, or proven
        // absent needle in an exact haystack.
        if needle == Some("")
            || same_path_args
            || (!rep_has_lits && needle.is_some() && needle == rep_exact)
            || matches!((src.text.const_str.as_deref(), needle), (Some(h), Some(n)) if !h.contains(n))
        {
            return AbsVal {
                text: LitOrigin { must_string: true, ..src.text },
                non_target_whole_lits: src.non_target_whole_lits,
                ..AbsVal::default()
            };
        }

        let folded_const = match (src.text.const_str.as_deref(), needle, rep_exact) {
            (Some(h), Some(n), Some(r)) => {
                bounded_str_replace(h, n, r, MAX_CONST_STR_BYTES).map(Arc::from)
            }
            _ => None,
        };

        let mut passthrough_spans = BitSet::default();
        let mut templated = BitSet::default();
        let mut scan_cache = needle
            .map(|needle_str| StrReplaceScanCache::new(src.text.const_str.as_deref(), needle_str));
        if let Some(cache) = scan_cache.as_mut() {
            let mut touched_keys: FxHashSet<(usize, (u32, u32))> = FxHashSet::default();
            for item_idx in src.text.spans.iter() {
                let item = self.tracked_items[item_idx];
                let query_text = self.lit_query_texts[item.lit_idx];
                if cache.touches_span(
                    item.lit_idx,
                    query_text,
                    item.span,
                    src.text.is_verbatim_lit(item.lit_idx),
                    |bytes| self.charge_scan(bytes),
                ) {
                    if self.shared_key_items.contains(item_idx) {
                        touched_keys.insert((item.lit_idx, item.span.key_range));
                    }
                    if let Some(obs) = obs.as_deref_mut() {
                        obs.mark_substituted_one(item_idx);
                    }
                } else {
                    passthrough_spans.insert(item_idx);
                    if src.text.templated.contains(item_idx) {
                        templated.insert(item_idx);
                    }
                }
            }
            self.retire_siblings(&mut passthrough_spans, &mut templated, &touched_keys, obs);
        } else {
            passthrough_spans = src.text.spans;
            templated = src.text.templated;
        }

        let mut out_whole_lits = BitSet::default();
        let mut non_target_whole_lits = BitSet::default();
        let mut out_modified_lits = src.text.modified_lits;
        let mut out_non_verbatim_lits = src.text.non_verbatim_lits;
        let mut out_rewritten_branch = src.text.rewritten_branch_lits;
        for lit_idx in src.text.whole_lits.iter() {
            let modified = match scan_cache.as_mut() {
                Some(cache) => {
                    cache.lit_contains_needle(lit_idx, self.lit_query_texts[lit_idx], |b| {
                        self.charge_scan(b)
                    })
                }
                None => true,
            };
            if modified {
                out_modified_lits.insert(lit_idx);
            } else {
                out_whole_lits.insert(lit_idx);
                if src.non_target_whole_lits.contains(lit_idx) {
                    non_target_whole_lits.insert(lit_idx);
                }
            }
        }

        if let Some(rep) = replace_arg {
            let embeds_rep = !rep.text.whole_lits.is_empty()
                && matches!(
                    (src.text.const_str.as_deref(), needle),
                    (Some(h), Some(n))
                        if self.charge_scan(h.len()) && str_replace_embeds_replacement(h, n)
                );
            passthrough_spans.union_in_place(&rep.text.spans);
            templated.union_in_place(&rep.text.templated);
            if embeds_rep {
                out_modified_lits.union_in_place(&rep.text.whole_lits);
            } else {
                out_whole_lits.union_in_place(&rep.text.whole_lits);
                non_target_whole_lits.union_in_place(&rep.non_target_whole_lits);
            }
            out_modified_lits.union_in_place(&rep.text.modified_lits);
            out_non_verbatim_lits.union_in_place(&rep.text.non_verbatim_lits);
            out_non_verbatim_lits.union_in_place(&rep.text.whole_lits);
            out_rewritten_branch.union_in_place(&rep.text.rewritten_branch_lits);
        }

        let may_be_empty = folded_const.as_deref() == Some("");
        AbsVal {
            text: LitOrigin {
                spans: passthrough_spans,
                templated,
                whole_lits: out_whole_lits,
                modified_lits: out_modified_lits,
                non_verbatim_lits: out_non_verbatim_lits,
                rewritten_branch_lits: out_rewritten_branch,
                const_str: folded_const,
                must_string: true,
                may_be_empty,
            },
            non_target_whole_lits,
            ..AbsVal::default()
        }
    }

    fn eval_str_template(
        &self,
        args: &[ExprIdx],
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        assign_ctx: AssignRewriteCtx<'_>,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let src = args
            .first()
            .map(|&a| {
                self.eval_expr(a, state, body, EvalUse::ReadValue, assign_ctx, obs.as_deref_mut())
            })
            .unwrap_or_default();
        let mut val_args: Vec<(LitOrigin, BitSet)> =
            Vec::with_capacity(args.len().saturating_sub(1));
        for &arg in args.iter().skip(1) {
            let v = self.eval_expr(
                arg,
                state,
                body,
                EvalUse::ReadValue,
                assign_ctx.without_flow(),
                obs.as_deref_mut(),
            );
            state.escaped_lits.union_in_place(&v.query_text.whole_lits);
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            val_args.push((v.text, v.non_target_whole_lits));
        }
        if use_kind == EvalUse::Discard {
            return AbsVal::default();
        }
        if args.is_empty() || val_args.len() > 10 {
            return AbsVal {
                text: LitOrigin { must_string: false, ..src.text },
                non_target_whole_lits: src.non_target_whole_lits,
                ..AbsVal::default()
            };
        }

        let value_count = val_args.len();
        let mut passthrough_spans = BitSet::default();
        let mut templated = BitSet::default();
        let mut touched_keys: FxHashSet<(usize, (u32, u32))> = FxHashSet::default();
        for item_idx in src.text.spans.iter() {
            let item = self.tracked_items[item_idx];
            let query_text = self.lit_query_texts[item.lit_idx];
            let (m_s, m_e) = (item.span.match_range.0 as usize, item.span.match_range.1 as usize);
            let already_templated = src.text.templated.contains(item_idx);
            let substituted = !already_templated
                && self.charge_scan(m_e.saturating_sub(m_s).max(1))
                && query_text
                    .get(m_s..m_e)
                    .is_some_and(|slice| slice_has_str_template_placeholder(slice, value_count));
            if substituted {
                if self.shared_key_items.contains(item_idx) {
                    touched_keys.insert((item.lit_idx, item.span.key_range));
                }
                if let Some(obs) = obs.as_deref_mut() {
                    obs.mark_substituted_one(item_idx);
                }
            } else {
                passthrough_spans.insert(item_idx);
                templated.insert(item_idx);
            }
        }
        self.retire_siblings(&mut passthrough_spans, &mut templated, &touched_keys, obs);
        let mut out_whole_lits = BitSet::default();
        let mut non_target_whole_lits = BitSet::default();
        let mut out_modified_lits = src.text.modified_lits;
        let mut out_non_verbatim_lits = src.text.non_verbatim_lits;
        let mut out_rewritten_branch = src.text.rewritten_branch_lits;
        for lit_idx in src.text.whole_lits.iter() {
            let hay = src.text.const_str.as_deref().unwrap_or(self.lit_query_texts[lit_idx]);
            if self.charge_scan(hay.len()) && slice_has_str_template_placeholder(hay, value_count) {
                out_modified_lits.insert(lit_idx);
            } else {
                out_whole_lits.insert(lit_idx);
                if src.non_target_whole_lits.contains(lit_idx) {
                    non_target_whole_lits.insert(lit_idx);
                }
            }
        }
        let need_layout = src.text.const_str.as_deref() == Some("")
            || val_args.iter().any(|(v, _)| {
                !v.whole_lits.is_empty() || v.may_be_empty || v.const_str.as_deref() == Some("")
            });
        let (embeds, may_be_empty) = need_layout
            .then(|| {
                src.text.const_str.as_deref().filter(|tpl| self.charge_scan(tpl.len())).map(|tpl| {
                    let mut flags = [(false, false); 10];
                    for (j, (v, _)) in val_args.iter().enumerate() {
                        let pos = v.const_str.as_deref() != Some("");
                        flags[j] = (pos && !v.may_be_empty, pos);
                    }
                    let layout = scan_str_template_layout(tpl);
                    let slice = &flags[..val_args.len()];
                    (layout.classify_slots(slice), layout.result_may_be_empty(slice))
                })
            })
            .flatten()
            .unwrap_or(([(false, false); 10], false));
        for (idx, (v, v_non_target)) in val_args.into_iter().enumerate() {
            let (definite_embed, possible_embed) = embeds[idx];
            passthrough_spans.union_in_place(&v.spans);
            templated.union_in_place(&v.templated);
            if possible_embed {
                out_modified_lits.union_in_place(&v.whole_lits);
            }
            if !definite_embed {
                out_whole_lits.union_in_place(&v.whole_lits);
                non_target_whole_lits.union_in_place(&v_non_target);
            }
            out_modified_lits.union_in_place(&v.modified_lits);
            out_non_verbatim_lits.union_in_place(&v.non_verbatim_lits);
            out_non_verbatim_lits.union_in_place(&v.whole_lits);
            out_rewritten_branch.union_in_place(&v.rewritten_branch_lits);
        }

        AbsVal {
            text: LitOrigin {
                spans: passthrough_spans,
                templated,
                whole_lits: out_whole_lits,
                modified_lits: out_modified_lits,
                non_verbatim_lits: out_non_verbatim_lits,
                rewritten_branch_lits: out_rewritten_branch,
                const_str: None,
                must_string: true,
                may_be_empty,
            },
            non_target_whole_lits,
            ..AbsVal::default()
        }
    }
}

fn collect_query_text_read_bases(body: &Body, base: ExprIdx, out: &mut FxHashSet<String>) {
    match body.expr_idx(base) {
        Expr::Path(name) => {
            out.insert(fold_lower_per_char(name.as_str()));
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            collect_query_text_read_bases(body, *then_expr, out);
            collect_query_text_read_bases(body, *else_expr, out);
        }
        _ => {}
    }
}

fn collect_expr_paths(
    body: &Body,
    roots: &[ExprIdx],
    visited: &mut FxHashSet<ExprIdx>,
    out: &mut FxHashSet<String>,
) {
    let mut stack: Vec<ExprIdx> = roots.to_vec();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        match body.expr_idx(cur) {
            Expr::Path(name) => {
                out.insert(fold_lower_per_char(name.as_str()));
            }
            Expr::BinaryOp { lhs, rhs, .. } => {
                stack.push(*lhs);
                stack.push(*rhs);
            }
            Expr::UnaryOp { expr: inner, .. } | Expr::Await { expr: inner } => stack.push(*inner),
            Expr::Ternary { condition, then_expr, else_expr } => {
                stack.push(*condition);
                stack.push(*then_expr);
                stack.push(*else_expr);
            }
            Expr::Call { callee, args } => {
                stack.push(*callee);
                stack.extend(args.iter().copied());
            }
            Expr::MethodCall { receiver, args, .. } => {
                stack.push(*receiver);
                stack.extend(args.iter().copied());
            }
            Expr::Field { base, .. } => stack.push(*base),
            Expr::Index { base, index } => {
                stack.push(*base);
                stack.push(*index);
            }
            Expr::Array(items) | Expr::New { args: items, .. } => {
                stack.extend(items.iter().copied());
            }
            Expr::Literal(_) | Expr::Missing => {}
        }
    }
}

fn collect_loop_stmts(body: &Body, stmts: &[StmtIdx], in_loop: bool, out: &mut FxHashSet<StmtId>) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if in_loop {
            out.insert(stmt_id);
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                collect_loop_stmts(body, &if_stmt.then_branch, in_loop, out);
                for (_, branch) in &if_stmt.elsif_branches {
                    collect_loop_stmts(body, branch, in_loop, out);
                }
                if let Some(else_branch) = &if_stmt.else_branch {
                    collect_loop_stmts(body, else_branch, in_loop, out);
                }
            }
            Stmt::PreprocIf(p) => {
                collect_loop_stmts(body, &p.then_branch, in_loop, out);
                for (_, _, branch) in &p.elsif_branches {
                    collect_loop_stmts(body, branch, in_loop, out);
                }
                if let Some(else_branch) = &p.else_branch {
                    collect_loop_stmts(body, else_branch, in_loop, out);
                }
            }
            Stmt::While { body: loop_body, .. }
            | Stmt::For { body: loop_body, .. }
            | Stmt::ForEach { body: loop_body, .. } => {
                collect_loop_stmts(body, loop_body, true, out);
            }
            Stmt::Try { body: try_body, except } => {
                collect_loop_stmts(body, try_body, in_loop, out);
                collect_loop_stmts(body, except, in_loop, out);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::{QueryLiteralFlowFacts, SpanMatchKind, TrackedQuerySpan};
    use crate::query_text_dataflow_scan::{
        scan_str_template_layout, slice_has_str_template_placeholder,
        str_replace_embeds_replacement, StrReplaceScanCache,
    };
    use crate::query_text_dataflow_state::{
        collect_shared_key_items, retire_rewritten_key_siblings, BitSet,
    };

    fn touches_span(
        query_text: &str,
        span: TrackedQuerySpan,
        src_const: Option<&str>,
        needle: &str,
    ) -> bool {
        touches_span_with_verbatim(query_text, span, src_const, needle, false)
    }

    fn touches_span_with_verbatim(
        query_text: &str,
        span: TrackedQuerySpan,
        src_const: Option<&str>,
        needle: &str,
        lit_is_verbatim: bool,
    ) -> bool {
        StrReplaceScanCache::new(src_const, needle).touches_span(
            0,
            query_text,
            span,
            lit_is_verbatim,
            |_| true,
        )
    }

    #[test]
    fn sparse_bitset_singletons_and_union_scale_linearly() {
        let mut acc = BitSet::default();
        for i in 0..512 {
            acc.insert(i);
        }
        assert!(acc.contains(0) && acc.contains(255) && acc.contains(511));
        assert!(!acc.contains(512));

        let mut other = BitSet::default();
        other.insert(1024);
        acc.union_in_place(&other);
        assert!(acc.contains(1024));
        assert_eq!(acc.iter().count(), 513);
    }

    #[test]
    fn str_replace_and_template_helpers_match_overlap_and_whole_segment_spans() {
        let q = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
        let kw_s = q.find("ПОДОБНО").unwrap() as u32;
        let pat_e = (q.find("NULL").unwrap() + "NULL".len()) as u32;
        let like_span = TrackedQuerySpan {
            key_range: (0, pat_e),
            match_range: (kw_s, pat_e),
            match_kind: SpanMatchKind::Overlap,
        };
        assert!(touches_span(q, like_span, Some(q), "NULL"));
        assert!(touches_span(q, like_span, Some(q), "ПОДОБНО"));
        assert!(!touches_span(q, like_span, Some(q), "Книги"));

        let tbl_s = q.find("Справочник.Книги").unwrap() as u32;
        let tbl_e = tbl_s + "Справочник.Книги".len() as u32;
        let table_span = TrackedQuerySpan {
            key_range: (tbl_s, tbl_e),
            match_range: (tbl_s, tbl_e),
            match_kind: SpanMatchKind::WholeSegment,
        };
        assert!(touches_span(q, table_span, Some(q), "Книги"));
        assert!(touches_span(q, table_span, Some(q), "Справочник.Книги"));
        assert!(!touches_span(q, table_span, Some(q), "Книг"));
        assert!(!touches_span(q, table_span, Some(q), "книги"));

        assert!(slice_has_str_template_placeholder("ПОДОБНО &Маска%1", 1));
        assert!(slice_has_str_template_placeholder("ПОДОБНО &Маска%(1)", 1));
        assert!(!slice_has_str_template_placeholder("ПОДОБНО &Маска%%1", 1));
        assert!(!slice_has_str_template_placeholder("ПОДОБНО &Маска%2", 1));

        let facts = QueryLiteralFlowFacts {
            rewritten_anywhere: true,
            modified_before_use: true,
            attested_ranges: Box::new([(10, 20), (30, 40)]),
            rewritten_ranges: Box::new([(30, 40)]),
        };
        assert!(facts.rewritten_anywhere);
        assert!(facts.is_range_attested(10, 20));
        assert!(!facts.is_range_attested(20, 30));
        assert!(facts.is_range_rewritten(30, 40));
        assert!(!facts.is_range_rewritten(10, 20));
    }

    #[test]
    fn overlap_scan_cache_scans_once_and_matches_left_to_right_non_overlapping() {
        let q = format!(
            "ВЫБРАТЬ &П00 // {}\nИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ",
            "a".repeat(32_768)
        );
        let tbl_s = q.find("Справочник.Товары").unwrap() as u32;
        let tbl_e = tbl_s + "Справочник.Товары".len() as u32;
        let span = TrackedQuerySpan {
            key_range: (tbl_s, tbl_e),
            match_range: (tbl_s, tbl_e),
            match_kind: SpanMatchKind::Overlap,
        };
        let mut charged = 0usize;
        let mut cache = StrReplaceScanCache::new(None, "&П00");
        for _ in 0..25 {
            assert!(!cache.touches_span(0, &q, span, true, |b| {
                charged += b;
                true
            }));
        }
        assert!(charged < q.len() + 64, "expected single scan of query_text, charged={charged}");

        // Adjacent Cyrillic needles must not falsely overlap while straddling needles must match.
        assert!(!touches_span(&q, span, None, "ИЗ "));
        assert!(!touches_span(&q, span, None, " КАК"));
        assert!(touches_span(&q, span, None, "ИЗ Справочник"));
        assert!(touches_span(&q, span, None, "Товары КАК"));

        // Non-overlapping left-to-right semantics: `PDF F` consumes the alias `F`, so `F F`
        // never crosses into `FOR UPDATE`, both directly, inside a concatenated string, and
        // when joined with another unmodified literal (`const_str == None`, `lit_is_verbatim`).
        let pdf_q = "SELECT * FROM Catalog.PDF F FOR UPDATE Catalog.PDF";
        let for_range = (pdf_q.find("FOR UPDATE").unwrap() as u32, pdf_q.len() as u32);
        let for_span = TrackedQuerySpan {
            key_range: for_range,
            match_range: for_range,
            match_kind: SpanMatchKind::Overlap,
        };
        assert!(!touches_span(pdf_q, for_span, Some(pdf_q), "F F"));
        let prefixed = format!("// header\n{pdf_q}");
        assert!(!touches_span(pdf_q, for_span, Some(&prefixed), "F F"));
        assert!(!touches_span_with_verbatim(pdf_q, for_span, None, "F F", true));
        // When `src_const` is unknown and the literal was previously altered, prefix alignment
        // is unknown so an overlapping `F F` straddling `FOR UPDATE` touches the span.
        assert!(touches_span_with_verbatim(pdf_q, for_span, None, "F F", false));

        // Sharing `StrReplaceScanCache` between Overlap spans and `lit_contains_needle` scans
        // a large verbatim literal at most once per `СтрЗаменить`.
        let mut combined_charged = 0usize;
        let mut shared_cache = StrReplaceScanCache::new(None, "&П00");
        assert!(!shared_cache.touches_span(0, &q, span, true, |b| {
            combined_charged += b;
            true
        }));
        assert!(shared_cache.lit_contains_needle(0, &q, |b| {
            combined_charged += b;
            true
        }));
        assert!(
            combined_charged < q.len() + 256,
            "expected single full scan across overlap + whole_lits, charged={combined_charged}"
        );
    }

    #[test]
    fn shared_key_items_and_sibling_retirement_scale_linearly() {
        let keys = [(0, (10, 20)), (0, (30, 40)), (0, (10, 20)), (1, (10, 20))];
        let shared = collect_shared_key_items(keys.len(), |i| keys[i]);
        assert!(shared.contains(0));
        assert!(shared.contains(2));
        assert!(!shared.contains(1));
        assert!(!shared.contains(3));

        let mut passthrough = BitSet::default();
        let mut templated = BitSet::default();
        for i in 0..8192 {
            passthrough.insert(i);
            templated.insert(i);
        }
        let mut touched: FxHashSet<(usize, (u32, u32))> = FxHashSet::default();
        for i in 0..4096 {
            touched.insert((0, (i as u32, i as u32 + 1)));
        }
        retire_rewritten_key_siblings(
            &mut passthrough,
            &mut templated,
            &touched,
            |i| (0, (i as u32, i as u32 + 1)),
            None,
        );
        assert_eq!(passthrough.iter().count(), 4096);
        assert_eq!(templated.iter().count(), 4096);
        assert!(!passthrough.contains(0) && !passthrough.contains(4095));
        assert!(passthrough.contains(4096) && passthrough.contains(8191));
    }

    #[test]
    fn str_replace_and_template_embedding_helpers() {
        assert!(!str_replace_embeds_replacement("#Запрос ", "#Запрос "));
        assert!(!str_replace_embeds_replacement(" #Запрос ", "#Запрос"));
        assert!(!str_replace_embeds_replacement("abc", ""));
        assert!(str_replace_embeds_replacement("#Запрос ЛЕВОЕ СОЕДИНЕНИЕ", "#Запрос"));
        assert!(str_replace_embeds_replacement("  ", " "));

        let l = scan_str_template_layout("%1%2");
        assert!(!l.has_literal_text);
        assert!(l.result_may_be_empty(&[(false, true), (false, true)]));
        assert!(!l.result_may_be_empty(&[(true, true), (false, true)]));
        assert_eq!(l.classify_slots(&[(true, true), (false, true)])[0], (false, true));
        assert_eq!(l.classify_slots(&[(true, true), (true, true)])[0], (true, true));
    }
}
