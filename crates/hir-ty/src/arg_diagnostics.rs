use std::sync::Arc;
use std::time::{Duration, Instant};

use base_db::FileIdInput;
use dataflow::reaching_defs::{DefSite, ReachingDefsResult};
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::{
    BindingId, DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, ModuleId, Name, StmtId,
};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;

use crate::body_flow::BodyFlow;
use crate::call_resolution::{
    resolve_candidates, ArgumentApplicability, ArgumentEvaluation, ArgumentParameter,
    CallRejection, CallResolution, CallSelection, CandidateDisposition, CandidateProvenance,
    CandidateRejection,
};
use crate::db::HirDatabase;
use crate::infer::{
    ArgCountVersionLimit, CallArgBinding, InferenceDiagnostic, OpenArgSuppressions,
};
use crate::narrow::{containing_expr_root, refine_by_expr_guards, NarrowSolution};

mod wrong_type_fn;
pub(crate) use wrong_type_fn::proven_expr_type;

#[cfg(test)]
mod tests;

/// Argument-shape diagnostics of one method: arity and type mismatches at
/// its call sites, judged after flow narrowing. Keyed by the method so a
/// body edit re-judges the edited body only; retained at the inference cap.
#[salsa::tracked(lru = 8192, heap_size = arg_diagnostics_heap, returns(clone))]
pub fn method_arg_diagnostics_query<'db>(
    db: &'db dyn HirDatabase,
    method: MethodIdInput<'db>,
) -> Arc<Vec<InferenceDiagnostic>> {
    let _span = tracing::info_span!("method_arg_diagnostics", ?method).entered();
    let method_id = method.method_id(db);
    let infer = db.infer_method_ref(method);
    let flow = BodyFlow::for_method(db, method, db.method_body_ref(method));
    Arc::new(body_arg_diagnostics(
        db,
        method_id.module.file_id,
        DefWithBodyId::Method(method_id.local_id),
        &flow,
        &infer.call_arg_bindings,
        &infer.expr_types,
        &infer.binding_types,
        &infer.dead_stmts,
        &infer.open_result_calls,
        None,
        &infer.open_arg_suppressions,
    ))
}

/// Sweep-mode retention for the per-method judgement, kept in step with the
/// rest of the per-method dataflow chain by `ide-db`.
pub fn set_arg_diagnostics_lru_capacity(db: &mut dyn crate::db::HirDatabase, cap: usize) {
    method_arg_diagnostics_query::set_lru_capacity(db, cap);
}

pub(crate) fn set_module_code_arg_diagnostics_lru_capacity(
    db: &mut dyn crate::db::HirDatabase,
    cap: usize,
) {
    module_code_arg_diagnostics_query::set_lru_capacity(db, cap);
}

/// The same judgement for the module-level code.
#[salsa::tracked(lru = 128, heap_size = arg_diagnostics_heap, returns(clone))]
pub fn module_code_arg_diagnostics_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<Vec<InferenceDiagnostic>> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("module_code_arg_diagnostics", ?file_id).entered();
    let infer = db.infer_module_code_ref(file_id);
    let module_bodies = db.module_bodies_ref(ModuleId { file_id });
    let Some(body) = module_bodies.module_code_arc() else {
        return Arc::new(Vec::new());
    };
    let flow = BodyFlow::for_module_code(db, file_id, body);
    Arc::new(body_arg_diagnostics(
        db,
        file_id,
        DefWithBodyId::ModuleCode,
        &flow,
        &infer.call_arg_bindings,
        &infer.expr_types,
        &infer.binding_types,
        &infer.dead_stmts,
        &infer.open_result_calls,
        None,
        &infer.open_arg_suppressions,
    ))
}

/// Argument diagnostics for one body, routed through an extension's effective
/// (`&ИзменениеИКонтроль`) or weaving (`&Перед`/`&После`/`&Вместо`) context when present.
pub fn routed_body_arg_diagnostics<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<hir_def::effective_module::EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> Vec<InferenceDiagnostic> {
    let module_id = ModuleId { file_id };
    if effective.is_none() && weaving.is_none() {
        return match owner {
            DefWithBodyId::Method(local_id) => {
                let method = MethodId { module: module_id, local_id };
                db.method_arg_diagnostics(MethodIdInput::new(db, method)).as_ref().clone()
            }
            DefWithBodyId::ModuleCode => db.module_code_arg_diagnostics(file_id).as_ref().clone(),
        };
    }
    if let Some(eid) = effective {
        if eid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        let infer = crate::infer::infer_effective_owner(db, eid, owner, body);
        let flow = BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)));
        return body_arg_diagnostics(
            db,
            file_id,
            owner,
            &flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.binding_types(),
            infer.dead_stmts(),
            infer.open_result_calls(),
            Some(&infer),
            infer.open_arg_suppressions(),
        );
    }
    if let Some(wid) = weaving {
        if wid.ext_file(db) != file_id {
            return Vec::new();
        }
        let bodies = db.module_bodies_ref(module_id);
        let body = match owner {
            DefWithBodyId::Method(local_id) => {
                bodies.lower_result(local_id).map(|l| &l.result.body)
            }
            DefWithBodyId::ModuleCode => bodies.module_code_arc(),
        };
        let Some(body) = body else {
            return Vec::new();
        };
        let infer = crate::infer::infer_weaving_owner(db, wid, owner, body);
        let flow = match owner {
            DefWithBodyId::Method(local_id) => BodyFlow::for_method(
                db,
                MethodIdInput::new(db, MethodId { module: module_id, local_id }),
                body,
            ),
            DefWithBodyId::ModuleCode => BodyFlow::for_module_code(db, file_id, body),
        };
        return body_arg_diagnostics(
            db,
            file_id,
            owner,
            &flow,
            infer.call_arg_bindings(),
            infer.expr_types(),
            infer.binding_types(),
            infer.dead_stmts(),
            infer.open_result_calls(),
            Some(&infer),
            infer.open_arg_suppressions(),
        );
    }
    Vec::new()
}

/// Every body's argument diagnostics of a file, paired with their owners —
/// the file view over the per-body memos, for readers that judge a whole
/// module at once.
pub fn file_arg_diagnostics(
    db: &dyn HirDatabase,
    file_id: FileId,
) -> Vec<(DefWithBodyId, InferenceDiagnostic)> {
    let module_id = ModuleId { file_id };
    let mut out = Vec::new();
    for decl in db.module_interface_ref(module_id).methods() {
        let owner = DefWithBodyId::Method(decl.id.local_id);
        let method = MethodIdInput::new(db, decl.id);
        out.extend(db.method_arg_diagnostics(method).iter().cloned().map(|d| (owner, d)));
    }
    out.extend(
        db.module_code_arg_diagnostics(file_id)
            .iter()
            .cloned()
            .map(|d| (DefWithBodyId::ModuleCode, d)),
    );
    out
}

fn arg_diagnostics_heap(v: &Arc<Vec<InferenceDiagnostic>>) -> usize {
    stdx::heap::vec_bytes::<InferenceDiagnostic>(v.len())
}

#[allow(clippy::too_many_arguments, reason = "per-body inference slices passed directly")]
fn body_arg_diagnostics(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    flow: &BodyFlow,
    bindings: &[CallArgBinding],
    expr_types: &FxHashMap<ExprId, TypeId>,
    binding_types: &FxHashMap<BindingId, TypeId>,
    dead_stmts: &[StmtId],
    open_result_calls: &[ExprId],
    routed_infer: Option<&crate::infer::InferOwnerResult>,
    open_arg_suppressions: &OpenArgSuppressions,
) -> Vec<InferenceDiagnostic> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let body: &Body = flow.body();
    let narrowing_enabled = db.type_narrowing_enabled();
    let start = Instant::now();

    // Narrowing is asked for once per body, and only once a call passes a
    // bare name as an argument (or a `Тип(...)` call inspects expressions).
    let mut narrow: Option<Option<Arc<NarrowSolution>>> = None;
    let mut values = DocumentedValues::new(db, flow, bindings, binding_types);
    // The guard callees a declaration takes over from the platform, and visible module-level
    // `Перем` names, asked once per body.
    let mut shadowed_guards: Option<FxHashSet<Name>> = None;
    let mut module_vars: Option<FxHashSet<Name>> = None;
    let mut expr_memo: FxHashMap<ExprId, Option<TypeId>> = FxHashMap::default();
    let paired_base = routed_infer.and_then(|inf| inf.paired_base());
    let mut out = Vec::new();
    for binding in bindings {
        // A branch no environment of this body compiles never reaches the
        // platform's argument check, so neither arity nor types are judged
        // there — `#Если Сервер И Не Сервер Тогда` typing hints are the common shape.
        if binding.in_dead_branch || open_arg_suppressions.calls.contains(&binding.call_expr) {
            continue;
        }
        let is_type_call =
            binding.args.len() == 1 && wrong_type_fn::is_platform_type_global_call(binding);
        if narrowing_enabled && narrow.is_none() {
            let needs_narrow = is_type_call
                || binding.args.iter().any(|arg_id| matches!(body.expr(*arg_id), Expr::Path(_)));
            if needs_narrow {
                shadowed_guards.get_or_insert_with(|| {
                    crate::narrow::shadowed_guard_callees_with_base(
                        db,
                        file_id,
                        owner,
                        body,
                        paired_base,
                    )
                });
                module_vars.get_or_insert_with(|| {
                    let dead_set: FxHashSet<hir_def::hir::StmtIdx> =
                        dead_stmts.iter().map(|s| s.to_idx()).collect();
                    crate::infer::module_variable_names(db, file_id, paired_base, body, &dead_set)
                        .call_mutable
                });
                narrow = Some(match routed_infer {
                    Some(infer) => {
                        crate::narrow::narrow_from_infer(db, file_id, owner, infer, flow, None)
                    }
                    None => db.narrow(file_id, owner),
                });
            }
        } else if is_type_call {
            shadowed_guards.get_or_insert_with(|| {
                crate::narrow::shadowed_guard_callees_with_base(
                    db,
                    file_id,
                    owner,
                    body,
                    paired_base,
                )
            });
            module_vars.get_or_insert_with(|| {
                let dead_set: FxHashSet<hir_def::hir::StmtIdx> =
                    dead_stmts.iter().map(|s| s.to_idx()).collect();
                crate::infer::module_variable_names(db, file_id, paired_base, body, &dead_set)
                    .call_mutable
            });
        }
        let narrow_solution = narrow.as_ref().and_then(|n| n.as_deref());
        let empty_set = FxHashSet::default();
        let shadowed_ref = shadowed_guards.as_ref().unwrap_or(&empty_set);
        let module_vars_ref = module_vars.as_ref().unwrap_or(&empty_set);

        let post_types: Vec<TypeId> = binding
            .args
            .iter()
            .map(|arg_id| {
                if open_arg_suppressions.args.contains(arg_id) {
                    return db.unknown();
                }
                let base = expr_types.get(arg_id).copied().unwrap_or_else(|| db.unknown());
                narrow_arg(
                    db,
                    narrowing_enabled,
                    narrow_solution,
                    body,
                    *arg_id,
                    base,
                    &mut values,
                    shadowed_ref,
                    module_vars_ref,
                )
            })
            .collect();

        if is_type_call && post_types.len() == 1 {
            if let Some(diag) = wrong_type_fn::check_wrong_type_function_usage(
                db,
                flow,
                open_result_calls,
                binding,
                expr_types,
                narrow_solution,
                &mut values,
                shadowed_ref,
                module_vars_ref,
                &mut expr_memo,
            ) {
                out.push(diag);
                continue;
            }
        }

        let mut documented = |index: usize| {
            binding.args.get(index).is_some_and(|arg| values.is_documented(*arg, binding.call_expr))
        };
        if let Some(diagnostic) = diagnostic_for_binding(db, binding, &post_types, &mut documented)
        {
            out.push(diagnostic);
        }
    }

    let elapsed = start.elapsed();
    if elapsed >= Duration::from_millis(100) {
        tracing::info!(
            ?owner,
            elapsed_ms = elapsed.as_millis() as u64,
            bindings = bindings.len(),
            diagnostics = out.len(),
            "Slow argument diagnostics of a body"
        );
    }
    out
}

#[allow(
    clippy::too_many_arguments,
    reason = "caller context passed directly without a single-use wrapper struct"
)]
fn narrow_arg(
    db: &dyn HirDatabase,
    narrowing_enabled: bool,
    narrow: Option<&NarrowSolution>,
    body: &Body,
    expr_id: ExprId,
    base: TypeId,
    values: &mut DocumentedValues<'_>,
    shadowed_guards: &FxHashSet<Name>,
    module_vars: &FxHashSet<Name>,
) -> TypeId {
    if !narrowing_enabled {
        return base;
    }
    let Expr::Path(name) = body.expr(expr_id) else {
        return base;
    };
    let mut rebound = |name: &Name, within: ExprIdx| {
        values.rebound_within(expr_id, name, within, module_vars, shadowed_guards, narrow)
    };
    let mut guard_shadowed =
        |callee: &Name| crate::narrow::is_guard_callee_shadowed(shadowed_guards, callee);
    match narrow {
        Some(result) => {
            let index = result.expr_index();
            if index.is_unreachable(result, expr_id.to_idx()) {
                return base;
            }
            // The exhausted-undefined repair runs only where the dataflow had no surfaced
            // narrowed answer: a surfaced answer (including a proven `Неопределено` literal or a
            // write inside the guarded branch) is authoritative.
            let flow = match index.narrowed_type_at(db, result, body, expr_id.to_idx(), name) {
                Some(narrowed) => crate::narrow::prefer_refined_base(db, narrowed, base),
                None if index.is_undefined_guard_exhausted(
                    db,
                    result,
                    body,
                    expr_id.to_idx(),
                    name,
                    base,
                ) =>
                {
                    db.unknown()
                }
                None => base,
            };
            index.refine_by_expr_guards(
                db,
                body,
                expr_id.to_idx(),
                name,
                flow,
                base,
                &mut rebound,
                &mut guard_shadowed,
            )
        }
        None => {
            let root = containing_expr_root(body, expr_id.to_idx());
            refine_by_expr_guards(
                db,
                body,
                root,
                expr_id.to_idx(),
                name,
                base,
                base,
                &mut rebound,
                &mut guard_shadowed,
            )
        }
    }
}

/// Whether the value of an argument expression is one the documentation typed:
/// the return of a function documented with a type, a parameter the body was
/// given its documented type for, or a local every reaching assignment of which
/// is such a value. Answered lazily, and only for arguments a call was rejected on.
pub(crate) struct DocumentedValues<'a> {
    db: &'a dyn HirDatabase,
    flow: &'a BodyFlow,
    body: &'a Body,
    bindings: &'a [CallArgBinding],
    bindings_by_call: std::cell::OnceCell<FxHashMap<ExprId, usize>>,
    pub(crate) enclosing_stmt: std::cell::OnceCell<Box<[Option<StmtId>]>>,
    hir_suppressed: std::cell::OnceCell<bool>,
    exec_defs: std::cell::OnceCell<Option<Arc<ReachingDefsResult>>>,
    stmt_reads: std::cell::OnceCell<Option<Arc<dataflow::reaching_defs::StatementReadIndex>>>,
    local_written_names: std::cell::OnceCell<FxHashSet<intern::NormName>>,
    for_loop_vars: std::cell::OnceCell<FxHashSet<intern::NormName>>,
    binding_types: &'a FxHashMap<BindingId, TypeId>,
    reaching: Option<Option<Arc<ReachingDefsResult>>>,
    memo: FxHashMap<(ExprId, ExprId), bool>,
}

impl<'a> DocumentedValues<'a> {
    pub(crate) fn new(
        db: &'a dyn HirDatabase,
        flow: &'a BodyFlow,
        bindings: &'a [CallArgBinding],
        binding_types: &'a FxHashMap<BindingId, TypeId>,
    ) -> Self {
        Self {
            db,
            flow,
            body: flow.body(),
            bindings,
            bindings_by_call: std::cell::OnceCell::new(),
            enclosing_stmt: std::cell::OnceCell::new(),
            hir_suppressed: std::cell::OnceCell::new(),
            exec_defs: std::cell::OnceCell::new(),
            stmt_reads: std::cell::OnceCell::new(),
            local_written_names: std::cell::OnceCell::new(),
            for_loop_vars: std::cell::OnceCell::new(),
            binding_types,
            reaching: None,
            memo: FxHashMap::default(),
        }
    }

    pub(crate) fn is_local_written(&self, name: &Name) -> bool {
        let written = self.local_written_names.get_or_init(|| {
            self.body
                .stmts_iter()
                .filter_map(|(_, s)| match s {
                    Stmt::Assign { target, .. } => match self.body.expr_idx(*target) {
                        Expr::Path(lhs) => Some(intern::NormName::intern(lhs.as_str())),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        });
        written.contains(&intern::NormName::intern(name.as_str()))
    }

    pub(crate) fn is_for_loop_var(&self, name: &Name) -> bool {
        let vars = self.for_loop_vars.get_or_init(|| {
            self.body
                .stmts_iter()
                .filter_map(|(_, s)| match s {
                    Stmt::For { var, .. } => {
                        Some(intern::NormName::intern(self.body.binding_idx(*var).name.as_str()))
                    }
                    _ => None,
                })
                .collect()
        });
        vars.contains(&intern::NormName::intern(name.as_str()))
    }

    fn binding_for_call(&self, call_expr: ExprId) -> Option<&CallArgBinding> {
        let index = self.bindings_by_call.get_or_init(|| {
            let mut map =
                FxHashMap::with_capacity_and_hasher(self.bindings.len(), Default::default());
            for (idx, binding) in self.bindings.iter().enumerate() {
                map.entry(binding.call_expr).or_insert(idx);
            }
            map
        });
        index.get(&call_expr).map(|&idx| &self.bindings[idx])
    }

    pub(crate) fn is_builtin_call(&self, callee_id: ExprId) -> bool {
        self.binding_for_call(callee_id).is_some_and(|binding| {
            let cands = binding.candidate.candidates.as_slice();
            !cands.is_empty()
                && cands
                    .iter()
                    .all(|c| matches!(c.id, crate::call_resolution::CandidateId::Builtin { .. }))
        })
    }

    pub(crate) fn is_hir_suppressed(&self) -> bool {
        *self.hir_suppressed.get_or_init(|| hir_def::body::events::hir_suppressed(self.body))
    }

    pub(crate) fn exec_defs(&self) -> Option<&Arc<ReachingDefsResult>> {
        self.exec_defs.get_or_init(|| self.flow.executable_reaching_defs(self.db)).as_ref()
    }

    pub(crate) fn stmt_reads(&self) -> Option<&dataflow::reaching_defs::StatementReadIndex> {
        self.stmt_reads
            .get_or_init(|| {
                self.exec_defs().map(|defs| {
                    Arc::new(dataflow::reaching_defs::StatementReadIndex::new(Arc::clone(defs)))
                })
            })
            .as_deref()
    }

    /// `call_expr` is the call `expr` is an argument of, as its binding names it.
    fn is_documented(&mut self, expr: ExprId, call_expr: ExprId) -> bool {
        if let Some(known) = self.memo.get(&(expr, call_expr)) {
            return *known;
        }
        // A value defined through itself (`Х = Х;` in a loop) proves nothing.
        self.memo.insert((expr, call_expr), false);
        let documented = match self.body.expr(expr) {
            // Inference binds a call under its callee expression, not the call itself.
            Expr::Call { callee, .. } => self.is_documented_call(ExprId::from_idx(*callee)),
            Expr::Path(name) => self.is_documented_name(expr, name.as_str(), call_expr),
            _ => false,
        };
        self.memo.insert((expr, call_expr), documented);
        documented
    }

    /// Every candidate of the call is a user function whose documentation gives
    /// the return a type: without one the signature takes the body's inferred
    /// return, which is computed.
    fn is_documented_call(&self, call_expr: ExprId) -> bool {
        let Some(binding) = self.binding_for_call(call_expr) else {
            return false;
        };
        let candidates = binding.candidate.candidates.as_slice();
        !candidates.is_empty()
            && candidates.iter().all(|candidate| match candidate.provenance {
                CandidateProvenance::UserMethod(id) => {
                    self.db.interface_method(MethodId::from(id)).is_some_and(|decl| {
                        decl.is_function
                            && crate::method_resolution::materialise_signature(
                                self.db,
                                &decl,
                                self.db.map_key_types_enabled(),
                            )
                            .ret != self.db.unknown()
                    })
                }
                CandidateProvenance::PlatformMethod { .. }
                | CandidateProvenance::Builtin(_)
                | CandidateProvenance::FunctionValue => false,
            })
    }

    fn is_documented_name(&mut self, expr: ExprId, name: &str, call_expr: ExprId) -> bool {
        let index = self.enclosing_stmt.get_or_init(|| self.body.build_enclosing_stmt_index());
        let Some(stmt) = index.get(expr.into_raw().into_u32() as usize).copied().flatten() else {
            return false;
        };
        // A call or `Выполнить` that may have rebound the local leaves a value nothing
        // documented. Its own call does not: it writes only after the argument is read.
        if self.rebinding_write_may_reach(expr, name, stmt) {
            return false;
        }
        let Some(defs) =
            self.reaching().and_then(|reaching| reaching.defs_for_var_at_stmt(name, stmt))
        else {
            return false;
        };
        !defs.is_empty()
            && defs.iter().all(|def| match def.def_site {
                DefSite::Parameter(binding) => self.binding_types.contains_key(&binding),
                DefSite::Assignment(stmt_raw) => match self.body.stmt(StmtId::from_raw(stmt_raw)) {
                    Stmt::Assign { value, .. } => {
                        self.is_documented(ExprId::from_idx(*value), call_expr)
                    }
                    _ => false,
                },
                DefSite::VarDecl(_)
                | DefSite::ForLoop(_)
                | DefSite::ForEachLoop(_)
                | DefSite::Unknown
                | DefSite::MayWrite(_) => false,
            })
    }

    pub(crate) fn rebinding_write_may_reach(&self, read: ExprId, name: &str, stmt: StmtId) -> bool {
        if self.is_hir_suppressed() {
            return true;
        }
        let Some(defs) = self.exec_defs() else {
            return true;
        };
        crate::possible_writes::rebinding_write_reaches_with_index(
            self.db,
            self.body,
            self.bindings,
            defs,
            name,
            read,
            stmt,
            self.stmt_reads(),
        )
    }

    /// Whether a call inside `within` may have rebound `name` before the read `read` is
    /// evaluated: a by-reference or unattested argument of a call that sits in that expression,
    /// or — for a module-level `Перем` — any non-constructor, non-guard call in `within` that
    /// may run before `read`. The call holding the read writes only after its arguments are read,
    /// so it never counts. Without a reaching-definitions solution the absence of such a call is
    /// unproven.
    pub(crate) fn rebound_within(
        &mut self,
        read: ExprId,
        name: &Name,
        within: ExprIdx,
        module_vars: &FxHashSet<Name>,
        shadowed_guards: &FxHashSet<Name>,
        narrow_solution: Option<&NarrowSolution>,
    ) -> bool {
        use dataflow::reaching_defs::WriteEventKind;

        if self.is_hir_suppressed() {
            return true;
        }
        // When narrowing already solved this body, reuse its pre-classified per-call
        // `rebound_calls`, `not_undefined_mutating_calls`, and by-ref/module alias sets
        // in a single pass instead of re-evaluating reaching `MayWrite` history per read.
        if let Some(sol) = narrow_solution {
            let folded = Name::new(intern::NormName::intern(name.as_str()).as_str());
            let is_by_ref = sol.by_ref_params.contains(&folded);
            let is_own_module = sol.own_module_vars.contains(&folded);
            let is_call_mutable_module = sol.call_mutable_module_vars.contains(&folded);
            let check_mutating_calls = (is_by_ref || is_call_mutable_module)
                && !sol.not_undefined_mutating_calls.is_empty();
            let check_rebound_calls = !sol.rebound_calls.is_empty();
            if !check_mutating_calls && !check_rebound_calls {
                return false;
            }
            return crate::narrow::expr_has_matching_call_before_read(
                self.body,
                within,
                within,
                read,
                &|expr| {
                    if check_mutating_calls && sol.not_undefined_mutating_calls.contains(&expr) {
                        return true;
                    }
                    if sol
                        .rebound_calls
                        .get(&expr)
                        .is_some_and(|names| names.iter().any(|n| n == &folded))
                    {
                        return true;
                    }
                    (is_by_ref || is_own_module)
                        && sol.arg_rebound_calls.get(&expr).is_some_and(|names| {
                            names.iter().any(|n| {
                                sol.by_ref_params.contains(n)
                                    || (is_by_ref && sol.own_module_vars.contains(n))
                            })
                        })
                },
            );
        }
        let Some(defs) = self.exec_defs().cloned() else {
            return true;
        };
        let index = self.enclosing_stmt.get_or_init(|| self.body.build_enclosing_stmt_index());
        let Some(stmt) = index.get(read.into_raw().into_u32() as usize).copied().flatten() else {
            return true;
        };
        let Some(reaching) = crate::possible_writes::defs_reaching_read_with_index(
            self.body,
            &defs,
            name.as_str(),
            read,
            stmt,
            self.stmt_reads(),
        ) else {
            return true;
        };
        let rebound_by_arg = reaching.iter().any(|def| {
            let DefSite::MayWrite(id) = def.def_site else {
                return false;
            };
            let rebinds =
                crate::possible_writes::rebinding(self.db, self.body, self.bindings, &defs, def)
                    .is_some_and(|rebinding| {
                        rebinding != crate::possible_writes::Rebinding::Cannot
                    });
            if !rebinds {
                return false;
            }
            match defs.write(id).map(|write| write.kind) {
                Some(WriteEventKind::Argument { call, .. }) => {
                    crate::narrow::expr_covers_expr(self.body, within, call.to_idx())
                }
                Some(WriteEventKind::Execute) => false,
                None => true,
            }
        });
        if rebound_by_arg {
            return true;
        }
        let target_norm = intern::NormName::intern(name.as_str());
        module_vars.contains(&Name::new(target_norm.as_str()))
            && crate::narrow::expr_has_mutating_call_before_read(
                self.body,
                within,
                read,
                shadowed_guards,
            )
    }

    fn reaching(&mut self) -> Option<Arc<ReachingDefsResult>> {
        self.reaching.get_or_insert_with(|| self.flow.reaching_defs(self.db)).clone()
    }
}

/// A call rejected on types is still sound when a rejected candidate failed only
/// on documented union values each of which has a member the slot admits.
fn relieved_by_documentation(
    db: &dyn TypeKernelDb,
    resolution: &CallResolution,
    documented: &mut dyn FnMut(usize) -> bool,
) -> bool {
    resolution.candidates.iter().any(|fact| {
        let CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible { arguments }) =
            &fact.disposition
        else {
            return false;
        };
        arguments
            .iter()
            .filter(|argument| argument.applicability == ArgumentApplicability::Incompatible)
            .all(|argument| match argument.parameter {
                ArgumentParameter::Declared { ty, .. } => {
                    crate::subtype::is_coercible_documented_union(db, argument.argument_ty, ty)
                        && documented(argument.index)
                }
                ArgumentParameter::MissingMetadata => false,
            })
    })
}

fn is_disjoint_argument(db: &dyn TypeKernelDb, argument: &ArgumentEvaluation) -> bool {
    match argument.parameter {
        ArgumentParameter::Declared { ty, .. } => {
            !crate::subtype::type_sets_overlap(db, ty, argument.argument_ty)
        }
        ArgumentParameter::MissingMetadata => false,
    }
}

/// Among type-rejected candidates, picks the one with the fewest disjoint mismatches
/// (ties broken by total incompatible arguments, then stable candidate identity) and
/// returns its first disjoint argument — or its first incompatible argument when every
/// incompatibility overlaps its slot. A candidate whose incompatibilities all overlap
/// its slots can succeed on some runtime branch and must not lose a tie to one with a
/// plainly disjoint argument; within one candidate, an overlapping argument must not
/// hide a plainly wrong argument after it. Doc-derived signatures treat every
/// incompatible argument as disjoint because `TypeMismatchByDocComment` does not
/// silence overlapping unions.
fn type_diagnostic_target(
    db: &dyn TypeKernelDb,
    binding: &CallArgBinding,
    resolution: &CallResolution,
) -> Option<(ArgumentEvaluation, bool)> {
    let signatures = binding.candidate.candidates.as_slice();
    resolution
        .candidates
        .iter()
        .enumerate()
        .filter_map(|(index, fact)| {
            let CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible { arguments }) =
                &fact.disposition
            else {
                return None;
            };
            let signature = signatures
                .get(index)
                .filter(|candidate| candidate.id == fact.id)
                .or_else(|| {
                    signatures
                        .binary_search_by_key(&fact.id, |candidate| candidate.id)
                        .ok()
                        .map(|pos| &signatures[pos])
                })?;
            let mut incompatible_count = 0usize;
            let mut first_incompatible = None;
            let mut disjoint_count = 0usize;
            let mut first_disjoint = None;
            for &argument in arguments.iter() {
                if argument.applicability != ArgumentApplicability::Incompatible {
                    continue;
                }
                incompatible_count += 1;
                first_incompatible.get_or_insert(argument);
                if signature.from_doc_comment || is_disjoint_argument(db, &argument) {
                    disjoint_count += 1;
                    first_disjoint.get_or_insert(argument);
                }
            }
            let reported = first_disjoint.or(first_incompatible)?;
            Some((
                (disjoint_count, incompatible_count, fact.id),
                reported,
                signature.from_doc_comment,
            ))
        })
        .min_by_key(|(key, _, _)| *key)
        .map(|(_, argument, from_doc_comment)| (argument, from_doc_comment))
}

fn diagnostic_for_binding(
    db: &dyn TypeKernelDb,
    binding: &CallArgBinding,
    post_types: &[TypeId],
    documented: &mut dyn FnMut(usize) -> bool,
) -> Option<InferenceDiagnostic> {
    let resolution = resolve_candidates(db, &binding.candidate.candidates, post_types);
    match resolution.selection {
        CallSelection::Unique { .. } | CallSelection::Ambiguous { .. } => None,
        CallSelection::Rejected(CallRejection::NoCandidates) => None,
        CallSelection::Rejected(CallRejection::Arity { fallback }) => {
            let signature = binding
                .candidate
                .candidates
                .as_slice()
                .iter()
                .find(|candidate| candidate.id == fallback.candidate)?;
            let found = post_types.len();
            let (total_count, version_limit) = match binding
                .min_platform
                .and_then(|minimum| signature.version_cap(minimum).map(|cap| (minimum, cap)))
            {
                // A call short of the required count is no business of the release,
                // though the lowered upper bound still describes what this platform accepts.
                Some((minimum, cap)) if found > cap.allowed => (
                    cap.allowed,
                    Some(ArgCountVersionLimit {
                        parameter: cap.parameter,
                        introduced: cap.introduced,
                        minimum,
                    }),
                ),
                Some((_, cap)) => (cap.allowed, None),
                None => (signature.params.len(), None),
            };
            Some(InferenceDiagnostic::MismatchedArgCount {
                call_expr: binding.call_expr,
                required_count: signature.required_args,
                total_count,
                found,
                version_limit,
            })
        }
        CallSelection::Rejected(CallRejection::Type) => {
            if relieved_by_documentation(db, &resolution, documented) {
                return None;
            }
            let (argument, from_doc_comment) = type_diagnostic_target(db, binding, &resolution)?;
            let ArgumentParameter::Declared { ty: expected, .. } = argument.parameter else {
                return None;
            };
            let expr = *binding.args.get(argument.index)?;
            Some(InferenceDiagnostic::TypeMismatch {
                expr,
                expected,
                actual: argument.argument_ty,
                from_doc_comment,
            })
        }
    }
}
