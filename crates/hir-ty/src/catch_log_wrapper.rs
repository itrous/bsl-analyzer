//! Interprocedural proof that a project procedure called from an `Исключение` handler
//! writes to the event log (directly or transitively, outside its own `Исключение`).
//!
//! Runs in `hir-ty` over per-method Salsa queries (`method_body_ref`, `method_cfg`,
//! `infer_owner`, `module_interface`, `module_metadata`) so caller diagnostics never depend
//! on whole-module `ModuleBodies`.

use std::sync::Arc;

use bsl_platform::security::registry;
use bsl_platform::{PlatformData, PlatformGlobalCatalog};
use cfg::{CfgEdgeType, CfgVertex, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::catch_class::{
    call_receiver_and_method, resolve_library_call_modules, statement_calls, CatchModuleContext,
};
use hir_def::hir::{ExprIdx, Stmt, StmtIdx};
use hir_def::{DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, ModuleId, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::call_resolution::{BuiltinCallableId, CallSelection, CandidateId};
use crate::db::HirDatabase;
use crate::infer::{
    infer_owner, CallArgBinding, InferOwnerResult, InferenceDiagnostic, UnresolvedMethodKind,
};
use crate::temp_file_wrapper::{binding_for_call, index_call_bindings, selected_user_targets};

/// shortcut: at most 64 project procedure bodies are evaluated per handler; once the budget
/// is reached, further wrapper calls remain unproven and the caller diagnostic stays.
const MAX_FOLLOWED: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCatchLog {
    /// A reachable called project procedure writes to the event log.
    Written,
    /// No call was proven to write to the event log, and a reachable call along the chain
    /// leads to an unresolved procedure whose effect could not be determined.
    Unknown(String),
    /// Every reachable called procedure was resolved and none writes to the event log
    /// (or no project call exists / search budget was reached without an unresolved call).
    Absent,
}

/// Inspects the procedures called from each `Исключение` handler in `try_stmts`, and those
/// they call, to determine whether each handler writes to the event log through a project
/// wrapper or calls an unresolved procedure.
///
/// Indexes the caller body (CFG reachability, preprocessor decisions, call bindings, and
/// library-module shadowing) at most once for all handlers in `try_stmts`.
pub fn catch_handlers_project_log(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    cfg: &ControlFlowGraph,
    inference: &InferOwnerResult,
    try_stmts: &[StmtId],
) -> FxHashMap<StmtId, ProjectCatchLog> {
    let mut results = FxHashMap::default();
    if try_stmts.is_empty() {
        return results;
    }

    let handler_calls: Vec<(StmtId, Vec<(StmtIdx, ExprId)>)> = try_stmts
        .iter()
        .filter_map(|&try_stmt| {
            let Stmt::Try { except, .. } = body.stmt(try_stmt) else {
                return None;
            };
            let calls = statement_calls(body, except, true);
            (!calls.is_empty()).then_some((try_stmt, calls))
        })
        .collect();
    if handler_calls.is_empty() {
        return results;
    }

    let index = BodyIndex::build(db, body, cfg, owner, inference);
    let mut live_per_handler: Vec<(StmtId, Vec<ExprId>)> = Vec::with_capacity(handler_calls.len());
    let mut unresolved_receivers: Vec<ExprIdx> = Vec::new();
    for (try_stmt, calls) in handler_calls {
        let live = index.filter_live_calls(body, calls);
        if live.is_empty() {
            continue;
        }
        collect_unresolved_receivers(body, &index.bindings, &live, &mut unresolved_receivers);
        live_per_handler.push((try_stmt, live));
    }
    if live_per_handler.is_empty() {
        return results;
    }

    let resolved_modules =
        resolve_body_library_modules(db, file_id, owner, body, &unresolved_receivers);
    let mut search =
        Search { db, memo: FxHashMap::default(), in_progress: FxHashMap::default(), steps: 0 };
    for (try_stmt, live_calls) in live_per_handler {
        search.steps = 0;
        let (outcome, _) =
            search.eval_live_calls(file_id, body, &index, &live_calls, &resolved_modules, false);
        results.insert(try_stmt, outcome);
    }
    results
}

#[derive(Clone, Copy, Default)]
struct EvalDep {
    /// Smallest active-stack depth reached via a back-edge within the current DFS frame.
    min_cycle_depth: Option<usize>,
    /// Whether any branch needed to prove the outcome hit `MAX_FOLLOWED`.
    hit_budget: bool,
}

impl EvalDep {
    const CLEAN: Self = Self { min_cycle_depth: None, hit_budget: false };

    fn merge(self, other: Self) -> Self {
        let min_cycle_depth = match (self.min_cycle_depth, other.min_cycle_depth) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self { min_cycle_depth, hit_budget: self.hit_budget || other.hit_budget }
    }
}

struct BodyIndex<'a> {
    dead_stmts: FxHashSet<StmtIdx>,
    reachable: FxHashSet<StmtId>,
    bindings: FxHashMap<ExprId, &'a CallArgBinding>,
    not_export_calls: FxHashSet<ExprId>,
}

impl<'a> BodyIndex<'a> {
    fn build(
        db: &dyn HirDatabase,
        body: &Body,
        cfg: &ControlFlowGraph,
        owner: DefWithBodyId,
        inference: &'a InferOwnerResult,
    ) -> Self {
        let dead_stmts = inference.dead_stmts().iter().map(|stmt| stmt.to_idx()).collect();
        let reachable = reachable_statements(db, body, cfg, owner, inference);
        let bindings = index_call_bindings(inference);
        let not_export_calls = inference
            .diagnostics()
            .iter()
            .filter_map(|diag| match diag {
                InferenceDiagnostic::UnresolvedMethodCall {
                    expr,
                    kind:
                        UnresolvedMethodKind::MethodNotExport
                        | UnresolvedMethodKind::SelfMethodNotExport,
                    ..
                } => Some(*expr),
                _ => None,
            })
            .collect();
        Self { dead_stmts, reachable, bindings, not_export_calls }
    }

    fn filter_live_calls(&self, body: &Body, calls: Vec<(StmtIdx, ExprId)>) -> Vec<ExprId> {
        calls
            .into_iter()
            .filter_map(|(stmt_idx, call)| {
                let live = !self.dead_stmts.contains(&stmt_idx)
                    && self.reachable.contains(&StmtId::from_idx(stmt_idx))
                    && !binding_for_call(&self.bindings, body, call)
                        .is_some_and(|b| b.in_dead_branch);
                live.then_some(call)
            })
            .collect()
    }
}

struct Search<'db> {
    db: &'db dyn HirDatabase,
    memo: FxHashMap<MethodId, ProjectCatchLog>,
    in_progress: FxHashMap<MethodId, usize>,
    steps: usize,
}

impl Search<'_> {
    fn eval_live_calls(
        &mut self,
        file_id: FileId,
        body: &Body,
        index: &BodyIndex<'_>,
        live_calls: &[ExprId],
        resolved_modules: &FxHashMap<ExprIdx, hir_def::Name>,
        allow_direct_event_log: bool,
    ) -> (ProjectCatchLog, EvalDep) {
        let mut first_unknown: Option<String> = None;
        let mut dep = EvalDep::CLEAN;

        for &call in live_calls {
            let binding = binding_for_call(&index.bindings, body, call);
            let user_targets = binding.map(selected_user_targets).unwrap_or_default();
            if !user_targets.is_empty() {
                if binding.is_some_and(|b| {
                    index.not_export_calls.contains(&call)
                        || index.not_export_calls.contains(&b.call_expr)
                }) {
                    continue;
                }
                let require_export = call_receiver_and_method(body, call.to_idx())
                    .is_some_and(|(receiver, _)| receiver.is_some());
                let (outcome, call_dep) = self.eval_targets(&user_targets, require_export);
                dep = dep.merge(call_dep);
                match outcome {
                    ProjectCatchLog::Written => return (ProjectCatchLog::Written, EvalDep::CLEAN),
                    ProjectCatchLog::Unknown(name) => {
                        if first_unknown.is_none() {
                            first_unknown = Some(name);
                        }
                    }
                    ProjectCatchLog::Absent => {}
                }
                continue;
            }

            if allow_direct_event_log
                && self.is_direct_event_log_call(file_id, body, call, binding, resolved_modules)
            {
                return (ProjectCatchLog::Written, EvalDep::CLEAN);
            }

            if first_unknown.is_none() {
                if let Some(name) =
                    self.unknown_call_name(file_id, body, call, binding, resolved_modules)
                {
                    first_unknown = Some(name);
                }
            }
        }

        let outcome = first_unknown.map_or(ProjectCatchLog::Absent, ProjectCatchLog::Unknown);
        (outcome, dep)
    }

    fn eval_targets(
        &mut self,
        targets: &[MethodId],
        require_export: bool,
    ) -> (ProjectCatchLog, EvalDep) {
        let mut first_unknown: Option<String> = None;
        let mut dep = EvalDep::CLEAN;
        let mut all_written = true;
        for &method in targets {
            if require_export && !self.method_is_export(method) {
                all_written = false;
                continue;
            }
            let (outcome, target_dep) = self.eval_method(method);
            dep = dep.merge(target_dep);
            match outcome {
                ProjectCatchLog::Written => {}
                ProjectCatchLog::Unknown(name) => {
                    all_written = false;
                    if first_unknown.is_none() {
                        first_unknown = Some(name);
                    }
                }
                ProjectCatchLog::Absent => {
                    all_written = false;
                }
            }
        }
        if all_written {
            (ProjectCatchLog::Written, EvalDep::CLEAN)
        } else if let Some(name) = first_unknown {
            (ProjectCatchLog::Unknown(name), dep)
        } else {
            (ProjectCatchLog::Absent, dep)
        }
    }

    fn eval_method(&mut self, method: MethodId) -> (ProjectCatchLog, EvalDep) {
        if let Some(known) = self.memo.get(&method) {
            return (known.clone(), EvalDep::CLEAN);
        }
        if let Some(&ancestor_depth) = self.in_progress.get(&method) {
            return (
                ProjectCatchLog::Absent,
                EvalDep { min_cycle_depth: Some(ancestor_depth), hit_budget: false },
            );
        }
        if self.steps >= MAX_FOLLOWED {
            return (ProjectCatchLog::Absent, EvalDep { min_cycle_depth: None, hit_budget: true });
        }
        self.db.unwind_if_revision_cancelled();
        self.steps += 1;
        let depth = self.in_progress.len();
        self.in_progress.insert(method, depth);

        let input = MethodIdInput::new(self.db, method);
        let body = self.db.method_body_ref(input);
        let calls = statement_calls(body, body.body_stmts_typed(), false);
        let (outcome, dep) = if calls.is_empty() {
            (ProjectCatchLog::Absent, EvalDep::CLEAN)
        } else {
            let cfg = self.db.method_cfg(input);
            let owner = DefWithBodyId::Method(method.local_id);
            let inference = infer_owner(self.db, method.module.file_id, owner);
            let index = BodyIndex::build(self.db, body, &cfg, owner, &inference);
            let live_calls = index.filter_live_calls(body, calls);
            if live_calls.is_empty() {
                (ProjectCatchLog::Absent, EvalDep::CLEAN)
            } else {
                let mut unresolved_receivers = Vec::new();
                collect_unresolved_receivers(
                    body,
                    &index.bindings,
                    &live_calls,
                    &mut unresolved_receivers,
                );
                let resolved_modules = resolve_body_library_modules(
                    self.db,
                    method.module.file_id,
                    owner,
                    body,
                    &unresolved_receivers,
                );
                self.eval_live_calls(
                    method.module.file_id,
                    body,
                    &index,
                    &live_calls,
                    &resolved_modules,
                    true,
                )
            }
        };

        self.in_progress.remove(&method);
        let outer_cycle = dep.min_cycle_depth.filter(|&c| c < depth);
        let out_dep = EvalDep { min_cycle_depth: outer_cycle, hit_budget: dep.hit_budget };
        if matches!(outcome, ProjectCatchLog::Written)
            || (!out_dep.hit_budget && out_dep.min_cycle_depth.is_none())
        {
            self.memo.insert(method, outcome.clone());
            (outcome, EvalDep::CLEAN)
        } else {
            (outcome, out_dep)
        }
    }

    fn method_is_export(&self, method: MethodId) -> bool {
        self.db
            .module_interface(method.module)
            .find_method_by_id(method)
            .is_some_and(|decl| decl.is_export)
    }

    fn is_direct_event_log_call(
        &self,
        file_id: FileId,
        body: &Body,
        call: ExprId,
        binding: Option<&CallArgBinding>,
        resolved_modules: &FxHashMap<ExprIdx, hir_def::Name>,
    ) -> bool {
        if is_platform_event_log_global_call(binding) {
            return true;
        }
        if binding
            .is_some_and(|b| matches!(b.candidate.resolution.selection, CallSelection::Rejected(_)))
        {
            return false;
        }
        let Some((Some(receiver), method)) = call_receiver_and_method(body, call.to_idx()) else {
            return false;
        };
        let Some(module) = resolved_modules.get(&receiver) else {
            return false;
        };
        registry().is_event_log_module_method(module.as_str(), method.as_str())
            && self.db.resolve_common_module(file_id, module.as_str()).is_none()
    }

    /// Names an unresolved call that should lead to a project procedure (either a bare
    /// non-platform call or a call on an unshadowed common module of the project).
    fn unknown_call_name(
        &self,
        file_id: FileId,
        body: &Body,
        call: ExprId,
        binding: Option<&CallArgBinding>,
        resolved_modules: &FxHashMap<ExprIdx, hir_def::Name>,
    ) -> Option<String> {
        if binding.is_some() {
            return None;
        }
        match call_receiver_and_method(body, call.to_idx())? {
            (None, method) => (!PlatformGlobalCatalog::instance().contains(method.as_str()))
                .then(|| method.to_string()),
            (Some(receiver), method) => {
                let module = resolved_modules.get(&receiver)?;
                self.db
                    .resolve_common_module(file_id, module.as_str())
                    .is_some()
                    .then(|| format!("{module}.{method}"))
            }
        }
    }
}

fn collect_unresolved_receivers(
    body: &Body,
    bindings: &FxHashMap<ExprId, &CallArgBinding>,
    live_calls: &[ExprId],
    out: &mut Vec<ExprIdx>,
) {
    for &call in live_calls {
        let binding = binding_for_call(bindings, body, call);
        if binding.is_some_and(|b| !selected_user_targets(b).is_empty()) {
            continue;
        }
        if let Some((Some(recv), _)) = call_receiver_and_method(body, call.to_idx()) {
            out.push(recv);
        }
    }
}

fn resolve_body_library_modules(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    unresolved_receivers: &[ExprIdx],
) -> FxHashMap<ExprIdx, hir_def::Name> {
    if unresolved_receivers.is_empty() {
        return FxHashMap::default();
    }
    let module = ModuleId::new(file_id);
    let interface = db.module_interface(module);
    let metadata = db.module_metadata(module);
    let method_decl = match owner {
        DefWithBodyId::Method(local_id) => {
            interface.find_method_by_id(MethodId { module, local_id })
        }
        DefWithBodyId::ModuleCode => None,
    };
    resolve_library_call_modules(body, unresolved_receivers, || {
        Some(CatchModuleContext {
            interface: Arc::clone(&interface),
            method: method_decl,
            metadata: Some(metadata),
        })
    })
}

/// Reachable statements of `body` across all valid compilation environments, skipping
/// `#Если`/`#ИначеЕсли`/`#Иначе` edges excluded by the preprocessor choices of each
/// compilation and labels defined only inside excluded branches.
fn reachable_statements(
    db: &dyn HirDatabase,
    body: &Body,
    cfg: &ControlFlowGraph,
    owner: DefWithBodyId,
    inference: &InferOwnerResult,
) -> FxHashSet<StmtId> {
    let compilations = inference.text_flow().compilations(body, owner, inference.implicit_locals());
    let mut reachable = FxHashSet::default();
    for compilation in &compilations {
        let label_flow = crate::value_origin::compiled_labels(body, owner, &compilation.excluded);
        match &label_flow {
            Some(lf) => {
                let active_cfg = lf.cfg(db);
                collect_reachable_in_compilation(&active_cfg, &compilation.choices, &mut reachable);
            }
            None => {
                collect_reachable_in_compilation(cfg, &compilation.choices, &mut reachable);
            }
        }
    }
    reachable
}

fn collect_reachable_in_compilation(
    cfg: &ControlFlowGraph,
    choices: &FxHashMap<hir_def::LocalRange, bool>,
    out: &mut FxHashSet<StmtId>,
) {
    let Some(start) = cfg.start() else { return };
    let mut visited = FxHashSet::default();
    let mut stack = vec![start];
    while let Some(vertex) = stack.pop() {
        if !visited.insert(vertex) {
            continue;
        }
        if let Some(stmt_id) = cfg.source_stmt_id(vertex) {
            out.insert(stmt_id);
        }
        if let Some(CfgVertex::BasicBlock(block)) = cfg.vertex(vertex) {
            out.extend(block.statements().iter().copied());
        }
        let preproc_choice = match cfg.vertex(vertex) {
            Some(CfgVertex::PreprocCondition(cond)) => choices.get(&cond.condition_range).copied(),
            _ => None,
        };
        for (target, kind) in cfg.outgoing_edges(vertex) {
            if !kind.is_executable() {
                continue;
            }
            if let Some(active) = preproc_choice {
                match kind {
                    CfgEdgeType::TrueBranch if !active => continue,
                    CfgEdgeType::FalseBranch if active => continue,
                    _ => {}
                }
            }
            stack.push(target);
        }
    }
}

fn is_platform_event_log_global_call(binding: Option<&CallArgBinding>) -> bool {
    let Some(binding) = binding else { return false };
    let is_event_log = |candidate: &CandidateId| match candidate {
        CandidateId::Builtin { callable: BuiltinCallableId::PlatformGlobal(id), .. } => {
            PlatformData::instance()
                .global_function_by_id(*id)
                .is_some_and(|func| registry().is_event_log_global(&func.name))
        }
        _ => false,
    };
    match &binding.candidate.resolution.selection {
        CallSelection::Unique { candidate } => is_event_log(candidate),
        CallSelection::Ambiguous { candidates } => {
            !candidates.is_empty() && candidates.iter().all(is_event_log)
        }
        CallSelection::Rejected(_) => false,
    }
}
