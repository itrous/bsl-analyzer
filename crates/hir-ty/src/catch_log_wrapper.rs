//! Interprocedural proof that a project procedure called from an `Исключение` handler
//! writes to the event log (directly or transitively, outside its own `Исключение`).
//!
//! Runs in `hir-ty` over per-method Salsa queries (`method_body_ref`, `method_cfg`,
//! `infer_owner`, `interface_method`, `module_metadata`) so caller diagnostics never depend
//! on whole-module `ModuleBodies` or unrelated methods in target modules.

use std::sync::Arc;

use bsl_platform::security::registry;
use bsl_platform::{PlatformData, PlatformGlobalCatalog};
use cfg::{CfgEdgeType, CfgVertex, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::catch_class::{
    call_receiver_and_method, resolve_library_call_modules, statement_calls, CatchModuleContext,
};
use hir_def::execution_env::{
    CompilationModes, EnvFlags, MOBILE_APP_CLIENT, MOBILE_RUNTIMES, MOBILE_SERVER,
};
use hir_def::hir::{ExprIdx, Stmt, StmtIdx};
use hir_def::item_tree::AnnotationKind;
use hir_def::preproc_condition::PreprocCondition;
use hir_def::{
    DefWithBodyId, ExprId, IdConversion, LocalRange, MethodId, MethodIdInput, ModuleId, StmtId,
};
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

    let index = BodyIndex::build(db, body, cfg, owner, inference, ActiveModes::Any);
    let mut live_per_handler: Vec<(StmtId, Vec<(ExprId, ActiveModes)>)> =
        Vec::with_capacity(handler_calls.len());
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
    let mut search = Search {
        db,
        memo: FxHashMap::default(),
        in_progress: FxHashMap::default(),
        provisional: FxHashMap::default(),
        steps: 0,
    };
    for (try_stmt, live_calls) in live_per_handler {
        search.steps = 0;
        search.provisional.clear();
        let (outcome, _) =
            search.eval_live_calls(file_id, body, &index, &live_calls, &resolved_modules, false);
        results.insert(try_stmt, outcome);
    }
    results
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ActiveModes {
    /// Execution environment is unknown/unscoped (standalone file or routed fallback).
    Any,
    /// Non-empty desktop and mobile compilation modes.
    Known(CompilationModes),
}

impl ActiveModes {
    fn from_compilation(modes: CompilationModes) -> Self {
        if modes.is_empty() {
            Self::Any
        } else {
            Self::Known(modes)
        }
    }

    fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Any, _) | (_, Self::Any) => Self::Any,
            (Self::Known(a), Self::Known(b)) => Self::Known(a.union(b)),
        }
    }

    fn intersect(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Any, x) | (x, Self::Any) => Some(x),
            (Self::Known(a), Self::Known(b)) => {
                let m = a.intersection(b);
                (!m.is_empty()).then_some(Self::Known(m))
            }
        }
    }
}

type EvalKey = (MethodId, ActiveModes);

#[derive(Clone, Copy, Default)]
struct EvalDep {
    /// Bitset of active DFS stack depths reached via back-edges (`MAX_FOLLOWED == 64`).
    cycle_depths: u64,
    /// Whether any branch needed to prove the outcome hit `MAX_FOLLOWED`.
    hit_budget: bool,
}

impl EvalDep {
    const CLEAN: Self = Self { cycle_depths: 0, hit_budget: false };

    fn merge(self, other: Self) -> Self {
        Self {
            cycle_depths: self.cycle_depths | other.cycle_depths,
            hit_budget: self.hit_budget || other.hit_budget,
        }
    }
}

struct BodyIndex<'a> {
    dead_stmts: FxHashSet<StmtIdx>,
    reachable: FxHashMap<StmtId, ActiveModes>,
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
        allowed_modes: ActiveModes,
    ) -> Self {
        let dead_stmts = inference.dead_stmts().iter().map(|stmt| stmt.to_idx()).collect();
        let reachable = reachable_statements(db, body, cfg, owner, inference, allowed_modes);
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

    fn filter_live_calls(
        &self,
        body: &Body,
        calls: Vec<(StmtIdx, ExprId)>,
    ) -> Vec<(ExprId, ActiveModes)> {
        calls
            .into_iter()
            .filter_map(|(stmt_idx, call)| {
                if self.dead_stmts.contains(&stmt_idx) {
                    return None;
                }
                let &modes = self.reachable.get(&StmtId::from_idx(stmt_idx))?;
                if binding_for_call(&self.bindings, body, call).is_some_and(|b| b.in_dead_branch) {
                    return None;
                }
                Some((call, modes))
            })
            .collect()
    }
}

struct Search<'db> {
    db: &'db dyn HirDatabase,
    memo: FxHashMap<EvalKey, ProjectCatchLog>,
    in_progress: FxHashMap<EvalKey, usize>,
    /// Results valid while every ancestor in the bitset remains active on `in_progress`.
    provisional: FxHashMap<EvalKey, (u64, ProjectCatchLog, EvalDep)>,
    steps: usize,
}

impl Search<'_> {
    fn eval_live_calls(
        &mut self,
        file_id: FileId,
        body: &Body,
        index: &BodyIndex<'_>,
        live_calls: &[(ExprId, ActiveModes)],
        resolved_modules: &FxHashMap<ExprIdx, hir_def::Name>,
        allow_direct_event_log: bool,
    ) -> (ProjectCatchLog, EvalDep) {
        let caller_module = ModuleId::new(file_id);
        let mut first_unknown: Option<String> = None;
        let mut dep = EvalDep::CLEAN;

        for &(call, call_modes) in live_calls {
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
                let (outcome, call_dep) =
                    self.eval_targets(caller_module, call_modes, &user_targets, require_export);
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
        caller_module: ModuleId,
        call_modes: ActiveModes,
        targets: &[MethodId],
        require_export: bool,
    ) -> (ProjectCatchLog, EvalDep) {
        let mut first_unknown: Option<String> = None;
        let mut dep = EvalDep::CLEAN;
        let mut all_written = true;
        for &method in targets {
            let decl = self.db.interface_method(method);
            if require_export && !decl.as_deref().is_some_and(|d| d.is_export) {
                all_written = false;
                continue;
            }
            let callee_modes =
                self.callee_allowed_modes(caller_module, call_modes, method, decl.as_deref());
            let (outcome, target_dep) = self.eval_method(method, callee_modes);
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

    fn callee_allowed_modes(
        &self,
        caller_module: ModuleId,
        caller_modes: ActiveModes,
        callee: MethodId,
        callee_decl: Option<&hir_def::MethodDecl>,
    ) -> ActiveModes {
        let ActiveModes::Known(mut allowed) = caller_modes else {
            return ActiveModes::Any;
        };
        let caller_envs = allowed.desktop[0] | allowed.desktop[1];
        let caller_mobile_client = (allowed.mobile & MOBILE_APP_CLIENT) != 0;
        let can_cross = if callee.module == caller_module {
            callee_decl.is_some_and(|decl| {
                decl.directives.iter().any(|dir| {
                    matches!(dir, AnnotationKind::AtServer | AnnotationKind::AtServerNoContext)
                })
            })
        } else {
            self.db
                .module_metadata(callee.module)
                .common_module
                .as_deref()
                .is_some_and(|cm| cm.is_server_call())
        };
        if can_cross {
            let desktop_crosses = if callee.module == caller_module {
                caller_envs.intersects(EnvFlags::ALL_CLIENTS)
            } else {
                caller_envs.intersects(EnvFlags::SERVER_CALL_CALLERS)
            };
            if desktop_crosses {
                allowed.desktop[1] = allowed.desktop[1] | EnvFlags::SERVER;
            }
            if caller_mobile_client {
                allowed.mobile |= MOBILE_SERVER;
            }
        }
        ActiveModes::Known(allowed)
    }

    fn eval_method(
        &mut self,
        method: MethodId,
        allowed_modes: ActiveModes,
    ) -> (ProjectCatchLog, EvalDep) {
        let key = (method, allowed_modes);
        if let Some(known) = self.memo.get(&key) {
            return (known.clone(), EvalDep::CLEAN);
        }
        if let Some(&ancestor_depth) = self.in_progress.get(&key) {
            return (
                ProjectCatchLog::Absent,
                EvalDep { cycle_depths: 1u64 << ancestor_depth, hit_budget: false },
            );
        }
        if let Some((_, outcome, dep)) = self.provisional.get(&key) {
            return (outcome.clone(), *dep);
        }
        if self.steps >= MAX_FOLLOWED {
            return (ProjectCatchLog::Absent, EvalDep { cycle_depths: 0, hit_budget: true });
        }
        self.db.unwind_if_revision_cancelled();
        self.steps += 1;
        let depth = self.in_progress.len();
        debug_assert!(depth < u64::BITS as usize);
        self.in_progress.insert(key, depth);

        let input = MethodIdInput::new(self.db, method);
        let body = self.db.method_body_ref(input);
        let calls = statement_calls(body, body.body_stmts_typed(), false);
        let (outcome, dep) = if calls.is_empty() {
            (ProjectCatchLog::Absent, EvalDep::CLEAN)
        } else {
            let cfg = self.db.method_cfg(input);
            let owner = DefWithBodyId::Method(method.local_id);
            let inference = infer_owner(self.db, method.module.file_id, owner);
            let index = BodyIndex::build(self.db, body, &cfg, owner, &inference, allowed_modes);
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

        self.in_progress.remove(&key);
        let self_bit = 1u64 << depth;
        self.provisional.retain(|_, (cycles, _, _)| (*cycles & self_bit) == 0);
        let outer_cycles = dep.cycle_depths & (self_bit - 1);
        let out_dep = EvalDep { cycle_depths: outer_cycles, hit_budget: dep.hit_budget };
        if matches!(outcome, ProjectCatchLog::Written)
            || (!out_dep.hit_budget && out_dep.cycle_depths == 0)
        {
            self.memo.insert(key, outcome.clone());
            (outcome, EvalDep::CLEAN)
        } else {
            if !out_dep.hit_budget {
                self.provisional.insert(key, (out_dep.cycle_depths, outcome.clone(), out_dep));
            }
            (outcome, out_dep)
        }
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
    live_calls: &[(ExprId, ActiveModes)],
    out: &mut Vec<ExprIdx>,
) {
    for &(call, _) in live_calls {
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

fn collect_preproc_conditions(body: &Body) -> FxHashMap<LocalRange, &PreprocCondition> {
    let mut conds = FxHashMap::default();
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::PreprocIf(preproc) = stmt {
            conds.insert(preproc.condition_range, &preproc.condition);
            for (range, cond) in preproc.elsif_branches.iter().zip(preproc.elsif_conditions.iter())
            {
                conds.insert(range.0, cond);
            }
        }
    }
    conds
}

/// Reachable statements of `body` paired with the compilation modes under which they execute,
/// skipping `#Если`/`#ИначеЕсли`/`#Иначе` edges excluded by the preprocessor choices of each
/// compilation and labels defined only inside excluded branches.
fn reachable_statements(
    db: &dyn HirDatabase,
    body: &Body,
    cfg: &ControlFlowGraph,
    owner: DefWithBodyId,
    inference: &InferOwnerResult,
    allowed_modes: ActiveModes,
) -> FxHashMap<StmtId, ActiveModes> {
    let preproc_conds = collect_preproc_conditions(body);
    let mut reachable: FxHashMap<StmtId, ActiveModes> = FxHashMap::default();

    // Standalone files without metadata (`environments == None`) still resolve all-modelled
    // `#Если` chains per concrete `(mode, env)` so contradictory paths across directives or
    // false exits of tautologies (`#Если Сервер Или Не Сервер`) never prove reachability.
    if inference.text_flow().environments.is_none()
        && !preproc_conds.is_empty()
        && preproc_conds.values().all(|cond| cond.is_mode_modelled())
    {
        let mut grouped: Vec<(FxHashMap<LocalRange, bool>, CompilationModes)> = Vec::new();
        let mut push_mode = |modes: CompilationModes, choices: FxHashMap<LocalRange, bool>| {
            if let Some((_, existing)) = grouped.iter_mut().find(|(c, _)| *c == choices) {
                *existing = existing.union(modes);
            } else {
                grouped.push((choices, modes));
            }
        };
        for mode in 0..=1usize {
            let server = Some(mode == 1);
            for env in EnvFlags::ALL.iter() {
                let mut desktop = [EnvFlags::EMPTY; 2];
                desktop[mode] = env;
                let modes = CompilationModes { desktop, mobile: 0 };
                if ActiveModes::Known(modes).intersect(allowed_modes).is_none() {
                    continue;
                }
                let mut choices = FxHashMap::default();
                for (&range, &cond) in &preproc_conds {
                    if let Some(val) = cond.eval_with(env, server) {
                        choices.insert(range, val);
                    }
                }
                push_mode(modes, choices);
            }
        }
        for (bit, runtime) in MOBILE_RUNTIMES {
            let modes = CompilationModes { desktop: [EnvFlags::EMPTY; 2], mobile: bit };
            if ActiveModes::Known(modes).intersect(allowed_modes).is_none() {
                continue;
            }
            let mut choices = FxHashMap::default();
            for (&range, &cond) in &preproc_conds {
                if let Some(val) = cond.eval_mobile_app(runtime) {
                    choices.insert(range, val);
                }
            }
            push_mode(modes, choices);
        }
        for (choices, modes) in &grouped {
            let Some(effective) = ActiveModes::Known(*modes).intersect(allowed_modes) else {
                continue;
            };
            collect_reachable_in_compilation(
                cfg,
                choices,
                &preproc_conds,
                effective,
                &mut reachable,
            );
        }
        return reachable;
    }

    let mut compilations =
        inference.text_flow().compilations(body, owner, inference.implicit_locals());
    if compilations.is_empty() {
        compilations.push(crate::infer::TextCompilation::default());
    }
    for compilation in &compilations {
        let comp_modes = ActiveModes::from_compilation(CompilationModes {
            desktop: compilation.environments,
            mobile: compilation.mobile,
        });
        let Some(effective) = comp_modes.intersect(allowed_modes) else {
            continue;
        };
        let label_flow = crate::value_origin::compiled_labels(body, owner, &compilation.excluded);
        match &label_flow {
            Some(lf) => {
                let active_cfg = lf.cfg(db);
                collect_reachable_in_compilation(
                    &active_cfg,
                    &compilation.choices,
                    &preproc_conds,
                    effective,
                    &mut reachable,
                );
            }
            None => {
                collect_reachable_in_compilation(
                    cfg,
                    &compilation.choices,
                    &preproc_conds,
                    effective,
                    &mut reachable,
                );
            }
        }
    }
    reachable
}

fn collect_reachable_in_compilation(
    cfg: &ControlFlowGraph,
    choices: &FxHashMap<LocalRange, bool>,
    preproc_conds: &FxHashMap<LocalRange, &PreprocCondition>,
    modes: ActiveModes,
    out: &mut FxHashMap<StmtId, ActiveModes>,
) {
    let Some(start) = cfg.start() else { return };
    let mut visited = FxHashSet::default();
    let mut stack = vec![start];
    let mut record = |stmt_id: StmtId| {
        out.entry(stmt_id)
            .and_modify(|existing| *existing = existing.union(modes))
            .or_insert(modes);
    };
    while let Some(vertex) = stack.pop() {
        if !visited.insert(vertex) {
            continue;
        }
        if let Some(stmt_id) = cfg.source_stmt_id(vertex) {
            record(stmt_id);
        }
        if let Some(CfgVertex::BasicBlock(block)) = cfg.vertex(vertex) {
            for &stmt_id in block.statements() {
                record(stmt_id);
            }
        }
        let preproc_choice = match cfg.vertex(vertex) {
            Some(CfgVertex::PreprocCondition(cond)) => {
                choices.get(&cond.condition_range).copied().or_else(|| {
                    preproc_conds.get(&cond.condition_range).and_then(|parsed| {
                        if parsed.is_contradiction() {
                            Some(false)
                        } else if parsed.is_tautology() {
                            Some(true)
                        } else {
                            None
                        }
                    })
                })
            }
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
