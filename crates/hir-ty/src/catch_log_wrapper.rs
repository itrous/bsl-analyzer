//! Interprocedural proof that a project procedure called from an `Исключение` handler
//! writes to the event log (directly or transitively, outside its own `Исключение`).
//!
//! Runs in `hir-ty` over per-method Salsa queries (`method_body_ref`, `method_cfg`,
//! `infer_owner`, `module_interface`, `module_metadata`) so caller diagnostics never depend
//! on whole-module `ModuleBodies`.

use std::sync::Arc;

use bsl_platform::security::registry;
use bsl_platform::{PlatformData, PlatformGlobalCatalog};
use cfg::ControlFlowGraph;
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
use crate::infer::{infer_owner, CallArgBinding, InferOwnerResult};
use crate::notify_array::reachable_statements;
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

/// Inspects the procedures that the `Исключение` handler of `try_stmt` calls, and those
/// they call, to determine whether the handler writes to the event log through a project
/// wrapper or calls an unresolved procedure.
pub fn catch_handler_project_log(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    cfg: &ControlFlowGraph,
    inference: &InferOwnerResult,
    try_stmt: StmtId,
) -> ProjectCatchLog {
    let Stmt::Try { except, .. } = body.stmt(try_stmt) else {
        return ProjectCatchLog::Absent;
    };
    let mut search =
        Search { db, memo: FxHashMap::default(), in_progress: FxHashSet::default(), steps: 0 };
    search.eval_stmts(EvalBody { file_id, owner, body, cfg, inference }, except, true, false).0
}

#[derive(Clone, Copy)]
struct EvalBody<'a> {
    file_id: FileId,
    owner: DefWithBodyId,
    body: &'a Body,
    cfg: &'a ControlFlowGraph,
    inference: &'a InferOwnerResult,
}

struct Search<'db> {
    db: &'db dyn HirDatabase,
    memo: FxHashMap<MethodId, ProjectCatchLog>,
    in_progress: FxHashSet<MethodId>,
    steps: usize,
}

impl Search<'_> {
    /// Evaluates reachable statement calls in `stmts`.
    /// Returns `(outcome, depended_on_cycle_or_budget)`.
    fn eval_stmts(
        &mut self,
        scope: EvalBody<'_>,
        stmts: &[StmtIdx],
        nested_handlers: bool,
        allow_direct_event_log: bool,
    ) -> (ProjectCatchLog, bool) {
        let EvalBody { file_id, owner, body, cfg, inference } = scope;
        let calls = statement_calls(body, stmts, nested_handlers);
        if calls.is_empty() {
            return (ProjectCatchLog::Absent, false);
        }
        let dead_stmts: FxHashSet<StmtIdx> =
            inference.dead_stmts().iter().map(|stmt| stmt.to_idx()).collect();
        let reachable = reachable_statements(cfg);
        let bindings = index_call_bindings(inference);

        let live_calls: Vec<(StmtIdx, ExprId)> = calls
            .into_iter()
            .filter(|&(stmt_idx, call)| {
                !dead_stmts.contains(&stmt_idx)
                    && reachable.contains(&StmtId::from_idx(stmt_idx))
                    && !binding_for_call(&bindings, body, call).is_some_and(|b| b.in_dead_branch)
            })
            .collect();
        if live_calls.is_empty() {
            return (ProjectCatchLog::Absent, false);
        }

        let unresolved_receivers: Vec<ExprIdx> = live_calls
            .iter()
            .filter_map(|&(_, call)| {
                let binding = binding_for_call(&bindings, body, call);
                let user_targets = binding.map(selected_user_targets).unwrap_or_default();
                if !user_targets.is_empty() {
                    return None;
                }
                call_receiver_and_method(body, call.to_idx()).and_then(|(recv, _)| recv)
            })
            .collect();
        let resolved_modules = if unresolved_receivers.is_empty() {
            FxHashMap::default()
        } else {
            let module = ModuleId::new(file_id);
            let interface = self.db.module_interface(module);
            let metadata = self.db.module_metadata(module);
            let method_decl = match owner {
                DefWithBodyId::Method(local_id) => {
                    interface.find_method_by_id(MethodId { module, local_id })
                }
                DefWithBodyId::ModuleCode => None,
            };
            resolve_library_call_modules(body, &unresolved_receivers, || {
                Some(CatchModuleContext {
                    interface: Arc::clone(&interface),
                    method: method_decl,
                    metadata: Some(metadata),
                })
            })
        };

        let mut first_unknown: Option<String> = None;
        let mut dep_cycle = false;

        for &(_, call) in &live_calls {
            let binding = binding_for_call(&bindings, body, call);
            let user_targets = binding.map(selected_user_targets).unwrap_or_default();
            if !user_targets.is_empty() {
                let (outcome, cycle) = self.eval_targets(&user_targets);
                dep_cycle |= cycle;
                match outcome {
                    ProjectCatchLog::Written => return (ProjectCatchLog::Written, false),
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
                && self.is_direct_event_log_call(file_id, body, call, binding, &resolved_modules)
            {
                return (ProjectCatchLog::Written, false);
            }

            if first_unknown.is_none() {
                if let Some(name) =
                    self.unknown_call_name(file_id, body, call, binding, &resolved_modules)
                {
                    first_unknown = Some(name);
                }
            }
        }

        let outcome = first_unknown.map_or(ProjectCatchLog::Absent, ProjectCatchLog::Unknown);
        (outcome, dep_cycle)
    }

    fn eval_targets(&mut self, targets: &[MethodId]) -> (ProjectCatchLog, bool) {
        let mut first_unknown: Option<String> = None;
        let mut dep_cycle = false;
        let mut all_written = true;
        for &method in targets {
            let (outcome, cycle) = self.eval_method(method);
            dep_cycle |= cycle;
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
            (ProjectCatchLog::Written, false)
        } else if let Some(name) = first_unknown {
            (ProjectCatchLog::Unknown(name), dep_cycle)
        } else {
            (ProjectCatchLog::Absent, dep_cycle)
        }
    }

    fn eval_method(&mut self, method: MethodId) -> (ProjectCatchLog, bool) {
        if let Some(known) = self.memo.get(&method) {
            return (known.clone(), false);
        }
        if self.in_progress.contains(&method) {
            return (ProjectCatchLog::Absent, true);
        }
        if self.steps >= MAX_FOLLOWED {
            return (ProjectCatchLog::Absent, true);
        }
        self.db.unwind_if_revision_cancelled();
        self.steps += 1;
        self.in_progress.insert(method);

        let input = MethodIdInput::new(self.db, method);
        let body = self.db.method_body_ref(input);
        let cfg = self.db.method_cfg(input);
        let owner = DefWithBodyId::Method(method.local_id);
        let inference = infer_owner(self.db, method.module.file_id, owner);

        let (outcome, dep_cycle) = self.eval_stmts(
            EvalBody {
                file_id: method.module.file_id,
                owner,
                body,
                cfg: &cfg,
                inference: &inference,
            },
            body.body_stmts_typed(),
            false,
            true,
        );

        self.in_progress.remove(&method);
        if matches!(outcome, ProjectCatchLog::Written) || !dep_cycle {
            self.memo.insert(method, outcome.clone());
        }
        (outcome, dep_cycle)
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
