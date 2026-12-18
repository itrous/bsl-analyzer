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
use stdx::case::CaseExt;
use vfs::FileId;

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;

use crate::body_flow::BodyFlow;
use crate::call_resolution::{
    resolve_candidates, ArgumentApplicability, ArgumentEvaluation, ArgumentParameter,
    CallRejection, CallResolution, CallSelection, CandidateDisposition, CandidateId,
    CandidateProvenance, CandidateRejection,
};
use crate::db::HirDatabase;
use crate::infer::{ArgCountVersionLimit, CallArgBinding, InferenceDiagnostic};
use crate::narrow::{containing_expr_root, refine_by_expr_guards, NarrowSolution};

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
    ))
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
) -> Vec<InferenceDiagnostic> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let body: &Body = flow.body();
    let narrowing_enabled = db.type_narrowing_enabled();
    let start = Instant::now();

    // Narrowing is asked for once per body, and only once a call passes a
    // bare name as an argument — the only shape narrowing can refine.
    let mut narrow: Option<Option<(Arc<NarrowSolution>, crate::narrow::NarrowExprIndex)>> = None;
    let mut values = DocumentedValues::new(db, flow, bindings, binding_types);
    // The guard callees a declaration takes over from the platform, and visible module-level
    // `Перем` names, asked once per body.
    let mut shadowed_guards: Option<FxHashSet<Name>> = None;
    let mut module_vars: Option<FxHashSet<Name>> = None;
    let mut out = Vec::new();
    for binding in bindings {
        // A branch no environment of this body compiles never reaches the
        // platform's argument check, so neither arity nor types are judged
        // there — `#Если Сервер И Не Сервер Тогда` typing hints are the common shape.
        if binding.in_dead_branch {
            continue;
        }
        if narrowing_enabled && narrow.is_none() {
            let any_path_arg =
                binding.args.iter().any(|arg_id| matches!(body.expr(*arg_id), Expr::Path(_)));
            if any_path_arg {
                shadowed_guards.get_or_insert_with(|| {
                    crate::narrow::shadowed_guard_callees(db, file_id, owner, body)
                });
                module_vars.get_or_insert_with(|| {
                    let dead_set: FxHashSet<hir_def::hir::StmtIdx> =
                        dead_stmts.iter().map(|s| s.to_idx()).collect();
                    crate::infer::module_variable_names(db, file_id, body, &dead_set).call_mutable
                });
                narrow = Some(db.narrow(file_id, owner).map(|result| {
                    let index = crate::narrow::NarrowExprIndex::build(body, result.cfg());
                    (result, index)
                }));
            }
        }
        let narrow_pair = narrow.as_ref().and_then(|n| n.as_ref());
        let empty_set = FxHashSet::default();
        let shadowed_ref = shadowed_guards.as_ref().unwrap_or(&empty_set);
        let module_vars_ref = module_vars.as_ref().unwrap_or(&empty_set);

        let post_types: Vec<TypeId> = binding
            .args
            .iter()
            .map(|arg_id| {
                let base = expr_types.get(arg_id).copied().unwrap_or_else(|| db.unknown());
                narrow_arg(
                    db,
                    narrowing_enabled,
                    narrow_pair,
                    body,
                    *arg_id,
                    base,
                    &mut values,
                    shadowed_ref,
                    module_vars_ref,
                )
            })
            .collect();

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
    narrow: Option<&(Arc<NarrowSolution>, crate::narrow::NarrowExprIndex)>,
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
    let narrow_solution = narrow.map(|(result, _)| result.as_ref());
    let mut rebound = |name: &Name, within: ExprIdx| {
        values.rebound_within(expr_id, name, within, module_vars, shadowed_guards, narrow_solution)
    };
    let mut guard_shadowed =
        |callee: &Name| crate::narrow::is_guard_callee_shadowed(shadowed_guards, callee);
    match narrow {
        Some((result, index)) => {
            if index.is_unreachable(result, expr_id.to_idx()) {
                return base;
            }
            let flow = index
                .narrowed_type_at(db, result, body, expr_id.to_idx(), name)
                .map_or(base, |narrowed| crate::narrow::prefer_refined_base(db, narrowed, base));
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
struct DocumentedValues<'a> {
    db: &'a dyn HirDatabase,
    flow: &'a BodyFlow,
    body: &'a Body,
    bindings: &'a [CallArgBinding],
    bindings_by_call: std::cell::OnceCell<FxHashMap<ExprId, usize>>,
    enclosing_stmt: std::cell::OnceCell<Box<[Option<StmtId>]>>,
    binding_types: &'a FxHashMap<BindingId, TypeId>,
    reaching: Option<Option<Arc<ReachingDefsResult>>>,
    memo: FxHashMap<(ExprId, ExprId), bool>,
}

impl<'a> DocumentedValues<'a> {
    fn new(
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
            binding_types,
            reaching: None,
            memo: FxHashMap::default(),
        }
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
        let index = self.bindings_by_call.get_or_init(|| {
            let mut map =
                FxHashMap::with_capacity_and_hasher(self.bindings.len(), Default::default());
            for (idx, binding) in self.bindings.iter().enumerate() {
                map.entry(binding.call_expr).or_insert(idx);
            }
            map
        });
        let Some(&binding_idx) = index.get(&call_expr) else {
            return false;
        };
        let binding = &self.bindings[binding_idx];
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

    fn rebinding_write_may_reach(&self, read: ExprId, name: &str, stmt: StmtId) -> bool {
        if hir_def::body::events::hir_suppressed(self.body) {
            return true;
        }
        let Some(defs) = self.flow.executable_reaching_defs(self.db) else {
            return true;
        };
        crate::possible_writes::rebinding_write_reaches(
            self.db,
            self.body,
            self.bindings,
            &defs,
            &name.fold_lower(),
            read,
            stmt,
        )
    }

    /// Whether a call inside `within` may have rebound `name` before the read `read` is
    /// evaluated: a by-reference or unattested argument of a call that sits in that expression,
    /// or — for a module-level `Перем` — any non-constructor, non-guard call in `within` that
    /// may run before `read`. The call holding the read writes only after its arguments are read,
    /// so it never counts. Without a reaching-definitions solution the absence of such a call is
    /// unproven.
    fn rebound_within(
        &mut self,
        read: ExprId,
        name: &Name,
        within: ExprIdx,
        module_vars: &FxHashSet<Name>,
        shadowed_guards: &FxHashSet<Name>,
        narrow_solution: Option<&NarrowSolution>,
    ) -> bool {
        use dataflow::reaching_defs::WriteEventKind;

        if hir_def::body::events::hir_suppressed(self.body) {
            return true;
        }
        let Some(defs) = self.flow.executable_reaching_defs(self.db) else {
            return true;
        };
        let index = self.enclosing_stmt.get_or_init(|| self.body.build_enclosing_stmt_index());
        let Some(stmt) = index.get(read.into_raw().into_u32() as usize).copied().flatten() else {
            return true;
        };
        let target_norm = intern::NormName::intern(name.as_str());
        let is_fast_ident = name
            .as_str()
            .chars()
            .all(|c| c.is_ascii() || matches!(c, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'));
        let mut keys = vec![name.as_str().fold_lower()];
        if !is_fast_ident {
            for (_, expr) in self.body.exprs_iter() {
                if let Expr::Path(n) = expr {
                    if intern::NormName::intern(n.as_str()) == target_norm {
                        let folded = n.as_str().fold_lower();
                        if !keys.contains(&folded) {
                            keys.push(folded);
                        }
                    }
                }
            }
        }
        let mut reaching = Vec::new();
        for key in &keys {
            let Some(part) =
                crate::possible_writes::defs_reaching_read(self.body, &defs, key, read, stmt)
            else {
                return true;
            };
            reaching.extend(part);
        }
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
                Some(WriteEventKind::Argument { call, arg, .. }) => {
                    if !is_fast_ident {
                        if let Expr::Path(arg_name) = self.body.expr(arg) {
                            if intern::NormName::intern(arg_name.as_str()) != target_norm {
                                return false;
                            }
                        }
                    }
                    crate::narrow::expr_covers_expr(self.body, within, call.to_idx())
                }
                Some(WriteEventKind::Execute) => false,
                None => true,
            }
        });
        if rebound_by_arg {
            return true;
        }
        if module_vars.contains(&Name::new(target_norm.as_str())) {
            let read_point = defs
                .events()
                .point_of(read)
                .unwrap_or(hir_def::body::events::EvalPoint::Stmt(stmt));
            let mutates = defs.events().stmts().iter().any(|stmt_events| {
                stmt_events.roots.iter().any(|root| {
                    root.point == read_point
                        && root.calls.iter().any(|c| {
                            !matches!(self.body.expr(c.call), Expr::New { .. })
                                && !crate::narrow::is_unshadowed_guard_call(
                                    self.body,
                                    c.call,
                                    shadowed_guards,
                                )
                                && narrow_solution
                                    .is_none_or(|sol| sol.call_may_rebind(c.call.to_idx(), name))
                                && crate::narrow::expr_covers_expr(
                                    self.body,
                                    within,
                                    c.call.to_idx(),
                                )
                                && !crate::narrow::expr_covers_expr(
                                    self.body,
                                    c.call.to_idx(),
                                    read.to_idx(),
                                )
                                && !crate::possible_writes::cannot_write_before_read(
                                    self.body, c.call, read,
                                )
                        })
                })
            });
            if mutates {
                return true;
            }
        }
        false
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

/// A call reports one argument, and an argument whose set overlaps the slot is not a mismatch
/// the analyzer can state. Reporting the first incompatible one regardless would let it hide a
/// plainly wrong argument after it.
fn first_disjoint_argument(
    db: &dyn TypeKernelDb,
    resolution: &CallResolution,
    candidate: CandidateId,
) -> Option<ArgumentEvaluation> {
    let fact = resolution.candidates.iter().find(|fact| fact.id == candidate)?;
    let CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible { arguments }) =
        &fact.disposition
    else {
        return None;
    };
    arguments
        .iter()
        .filter(|argument| argument.applicability == ArgumentApplicability::Incompatible)
        .find(|argument| match argument.parameter {
            ArgumentParameter::Declared { ty, .. } => {
                !crate::subtype::type_sets_overlap(db, ty, argument.argument_ty)
            }
            ArgumentParameter::MissingMetadata => false,
        })
        .copied()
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
            let fallback = resolution.type_fallback()?;
            let signature = binding
                .candidate
                .candidates
                .as_slice()
                .iter()
                .find(|candidate| candidate.id == fallback.candidate)?;
            let argument = if signature.from_doc_comment {
                fallback.argument
            } else {
                first_disjoint_argument(db, &resolution, fallback.candidate)
                    .unwrap_or(fallback.argument)
            };
            let ArgumentParameter::Declared { ty: expected, .. } = argument.parameter else {
                return None;
            };
            Some(InferenceDiagnostic::TypeMismatch {
                expr: *binding.args.get(argument.index)?,
                expected,
                actual: argument.argument_ty,
                from_doc_comment: signature.from_doc_comment,
            })
        }
    }
}
