use base_db::FileIdInput;
use bsl_platform::deprecation::{self, ElementKind, Lookup};
use bsl_platform::security::Category as SecurityCategory;
use bsl_platform::{CallValueEffect, CallValueEffectTarget, MemberSurface, ParamPassing};
use bsl_types::builders::Builders;
use bsl_types::facet::{DateComponent, FormDataFacet, MdoRefFacet, ProjectionSource};
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{ConfigId, Projection, TypeId, TypeKind};
use bsl_types::testing::RootConfigCtx;
use cfg_types::{BindingId, IdConversion};
use dataflow::catch_outcome::CallEffect;
use hir_def::body::Body;
use hir_def::effective_module::EffectiveModuleId;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx, UnaryOp};
use hir_def::module_interface::ModuleInterface;
use hir_def::resolver::Resolver;
use hir_def::weaving::{Interception, WeavingModuleId};
use hir_def::{DefWithBodyId, ExprId, MethodIdInput, Name, StmtId};
use intern::NormName;
use once_cell::sync::Lazy;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::sync::Arc;
use stdx::case::CaseExt;
use tracing::{debug, info, trace};
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::builtin;
use crate::call_resolution::{
    BuiltinCallableId, CallParamMode, CallSignature, CandidateId, PlatformSignatureSlot,
};
use crate::db::HirDatabase;
use crate::definite_init;
use crate::lower::TyLoweringContext;
use crate::method_resolution;

#[path = "infer_branch_flow.rs"]
mod branch_flow;
#[path = "infer_replacement.rs"]
mod replacement;
pub use replacement::{replacement_applicability, ReplacementApplicability};

static DEPRECATED_PLATFORM_MEMBER_OWNERS: Lazy<FxHashSet<String>> = Lazy::new(|| {
    let mut owners = FxHashSet::default();
    for entry in deprecation::registry().entries() {
        if !matches!(entry.element_kind, ElementKind::Method | ElementKind::Property) {
            continue;
        }
        if let Some(owner) = entry.owner {
            owners.insert(owner.ru.fold_lower());
            if !owner.en.is_empty() {
                owners.insert(owner.en.fold_lower());
            }
        }
    }
    owners
});

/// Heap-size estimators wired into salsa's `heap_size` hook (the `salsa_unstable`
/// memory report). salsa's default reports only the fixed slot stack size — the
/// `Arc` pointer — so the collections behind these memoised results are otherwise
/// invisible. These return an approximate live-heap byte count: hashbrown table
/// capacity is derived from length (load factor 7/8, rounded to a power of two),
/// owned `String`/`Vec` payloads are summed, and small `Copy` ids are counted by
/// `size_of`. Over-approximate by design; the goal is a per-ingredient memory map,
/// not exact accounting.
pub(crate) mod heap_estimate {
    use super::*;
    use std::mem::size_of;

    pub(crate) use stdx::heap::{map_table_bytes, vec_bytes};

    fn query_facts_heap(facts: &crate::query_in_loop::BodyQueryFacts) -> usize {
        vec_bytes::<crate::query_in_loop::QueryExecutionSite>(facts.executions.len())
            + vec_bytes::<crate::query_in_loop::LocalQueryCall>(facts.local_calls.len())
    }

    /// Heap of the `expr`/`binding`-keyed maps plus their owned-string and
    /// nested-vec payloads, shared by all three inference-result shapes.
    fn body_maps_heap(
        var_types: &FxHashMap<String, TypeId>,
        implicit_locals: &FxHashMap<String, ImplicitLocalInfo>,
        binding_types: &FxHashMap<BindingId, TypeId>,
        expr_types: &FxHashMap<ExprId, TypeId>,
        diagnostics_len: usize,
        call_arg_bindings_len: usize,
    ) -> usize {
        let mut b = map_table_bytes::<ExprId, TypeId>(expr_types.len());
        b += map_table_bytes::<BindingId, TypeId>(binding_types.len());
        b += map_table_bytes::<String, TypeId>(var_types.len());
        for k in var_types.keys() {
            b += k.capacity();
        }
        b += map_table_bytes::<String, ImplicitLocalInfo>(implicit_locals.len());
        for (k, info) in implicit_locals {
            b += k.capacity() + vec_bytes::<ImplicitLocalAssignment>(info.assignments.len());
        }
        b += vec_bytes::<InferenceDiagnostic>(diagnostics_len);
        b += vec_bytes::<CallArgBinding>(call_arg_bindings_len);
        b
    }

    pub(crate) fn inference_result_heap(v: &Arc<InferenceResult>) -> usize {
        let r = &**v;
        let mut b = size_of::<InferenceResult>();
        b +=
            map_table_bytes::<DefWithBodyId, FxHashMap<ExprId, TypeId>>(r.expr_types_by_body.len());
        for inner in r.expr_types_by_body.values() {
            b += map_table_bytes::<ExprId, TypeId>(inner.len());
        }
        b += map_table_bytes::<DefWithBodyId, FxHashMap<BindingId, TypeId>>(
            r.binding_types_by_body.len(),
        );
        for inner in r.binding_types_by_body.values() {
            b += map_table_bytes::<BindingId, TypeId>(inner.len());
        }
        b += map_table_bytes::<String, TypeId>(r.var_types.len());
        for k in r.var_types.keys() {
            b += k.capacity();
        }
        b += map_table_bytes::<DefWithBodyId, FxHashMap<String, ImplicitLocalInfo>>(
            r.implicit_locals_by_body.len(),
        );
        for inner in r.implicit_locals_by_body.values() {
            b += map_table_bytes::<String, ImplicitLocalInfo>(inner.len());
            for (k, info) in inner {
                b += k.capacity() + vec_bytes::<ImplicitLocalAssignment>(info.assignments.len());
            }
        }
        b += vec_bytes::<(DefWithBodyId, InferenceDiagnostic)>(r.diagnostics.len());
        b += vec_bytes::<CallArgBinding>(r.call_arg_bindings.len());
        b += map_table_bytes::<DefWithBodyId, crate::query_in_loop::BodyQueryFacts>(
            r.query_facts_by_body.len(),
        );
        b += r.query_facts_by_body.values().map(query_facts_heap).sum::<usize>();
        b
    }

    pub(crate) fn body_inference_result_heap(v: &Arc<BodyInferenceResult>) -> usize {
        let r = &**v;
        size_of::<BodyInferenceResult>()
            + body_maps_heap(
                &r.var_types,
                &r.implicit_locals,
                &r.binding_types,
                &r.expr_types,
                r.diagnostics.len(),
                r.call_arg_bindings.len(),
            )
            + vec_bytes::<ExprId>(r.return_expr_ids.len())
            + vec_bytes::<intern::NormName>(r.text_flow.torn_exports.len())
            + map_table_bytes::<ExprId, ()>(r.text_flow.local_writes.len())
            + map_table_bytes::<ExprId, NotifyConstructorEnvironment>(
                r.notify_constructor_environments.len(),
            )
            + map_table_bytes::<ExprId, (BareNameOrigin, TypeId)>(
                r.notify_receiver_resolutions.len(),
            )
            + map_table_bytes::<ExprId, ()>(r.notify_receiver_indeterminate.len())
            + query_facts_heap(&r.query_facts)
    }

    pub(crate) fn module_code_inference_result_heap(v: &Arc<ModuleCodeInferenceResult>) -> usize {
        let r = &**v;
        size_of::<ModuleCodeInferenceResult>()
            + vec_bytes::<intern::NormName>(r.text_flow.torn_exports.len())
            + map_table_bytes::<ExprId, ()>(r.text_flow.local_writes.len())
            + body_maps_heap(
                &r.var_types,
                &r.implicit_locals,
                &r.binding_types,
                &r.expr_types,
                r.diagnostics.len(),
                r.call_arg_bindings.len(),
            )
            + map_table_bytes::<ExprId, NotifyConstructorEnvironment>(
                r.notify_constructor_environments.len(),
            )
            + map_table_bytes::<ExprId, (BareNameOrigin, TypeId)>(
                r.notify_receiver_resolutions.len(),
            )
            + map_table_bytes::<ExprId, ()>(r.notify_receiver_indeterminate.len())
            + query_facts_heap(&r.query_facts)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InferenceResult {
    pub expr_types_by_body: FxHashMap<DefWithBodyId, FxHashMap<ExprId, TypeId>>,

    pub var_types: FxHashMap<String, TypeId>,

    pub binding_types_by_body: FxHashMap<DefWithBodyId, FxHashMap<BindingId, TypeId>>,

    pub implicit_locals_by_body: FxHashMap<DefWithBodyId, FxHashMap<String, ImplicitLocalInfo>>,

    pub diagnostics: Vec<(DefWithBodyId, InferenceDiagnostic)>,

    pub call_arg_bindings: Vec<CallArgBinding>,

    /// Every body of the module, the bodies whose other facts an effective fold leaves out
    /// included: a query reached through a local call may sit in any of them.
    pub query_facts_by_body: FxHashMap<DefWithBodyId, crate::query_in_loop::BodyQueryFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplicitLocalInfo {
    pub name: Name,
    pub first_assignment: ExprId,
    pub ty: TypeId,
    pub assignments: Vec<ImplicitLocalAssignment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplicitLocalAssignment {
    pub target: ExprId,
    pub ty: TypeId,
}

/// One definition reaching a use: the statement that made it, and the type
/// inference recorded for the value it puts in the variable.
///
/// `stmt` is `None` for a definition that is not a statement at all — a
/// parameter, a bare `Перем`, a loop binding, a possible write. `ty` is `None`
/// when inference recorded no type for it, which is the ordinary answer for a
/// BSL parameter: the language declares none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReachingDef {
    stmt: Option<StmtId>,
    binding: Option<BindingId>,
    ty: Option<TypeId>,
    /// A call taking the name bare or a `Выполнить` may have rebound it to a
    /// value this body does not show, or may have left it as it was.
    possible_write: bool,
}

/// A changed method's return under effective inference: its type, and whether its body may
/// return a value of no known type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveReturn {
    pub ty: TypeId,
    pub open: bool,
}

enum LoopRebind {
    NoLoop,
    Inside(StmtIdx),
    Ambiguous,
}

/// The state of one [`InferenceContext::types_on_every_path`] query.
///
/// A local read reached through several definitions is resolved once: copying a local
/// through a chain of branches would otherwise revisit it once per path.
#[derive(Default)]
struct PathWalk {
    /// The local reads being resolved.
    active: Vec<ExprId>,
    resolved: FxHashMap<ExprId, Option<Vec<TypeId>>>,
    /// Whether a value read through no local is vouched for by its own inferred type: a call, a
    /// literal, a constructor or a global. The type of a metadata object such a value yields does
    /// not depend on the path that reached it, unlike a platform object's facets.
    inferred_leaves: bool,
    /// Reaching definitions to answer local reads with, in place of the module's memoised ones.
    /// A read in a branch or loop header is then answered too, by what that header reads.
    own_defs: Option<Arc<dataflow::reaching_defs::ReachingDefsResult>>,
    /// Whether a call or `Выполнить` that may rebind a local read through
    /// [`Self::own_defs`] vouches for nothing, or is passed over.
    weigh_possible_writes: bool,
    /// An initial path with no value defeats a proof about the receiver of a platform call.
    require_known_on_every_path: bool,
    /// Refuse module-level `Перем` and application-module exports that another method can mutate.
    reject_shared_vars: bool,
    /// Call bindings by callee expression, also used while proving earlier calls harmless.
    call_bindings: FxHashMap<ExprId, usize>,
}

/// What a definition reaching a read takes its value from.
#[derive(Clone, Copy)]
enum DefinitionSource {
    /// The right-hand side of an assignment.
    Value(ExprId),
    /// The collection a `Для Каждого` iterates.
    LoopElement(ExprId),
    /// A parameter, a declaration, a `Для` counter or anything else whose value is not an
    /// expression of this body.
    Opaque,
}

/// Memoised body-level properties shared across call sites inside [`InferenceContext::query_facts`].
#[derive(Default)]
struct QueryFactsCache {
    has_unresolved_jump: Option<bool>,
    has_exits: Option<bool>,
    possible_register_vars: Option<FxHashSet<NormName>>,
}

impl QueryFactsCache {
    fn has_unresolved_jump(&mut self, ctx: &InferenceContext<'_>) -> bool {
        *self
            .has_unresolved_jump
            .get_or_insert_with(|| hir_def::body::events::has_unresolved_jump(&ctx.body))
    }

    fn has_exits(&mut self, ctx: &InferenceContext<'_>) -> bool {
        *self.has_exits.get_or_insert_with(|| {
            ctx.body.stmts_iter().any(|(_, stmt)| {
                matches!(
                    stmt,
                    Stmt::Return { .. }
                        | Stmt::Break
                        | Stmt::Continue
                        | Stmt::Raise { .. }
                        | Stmt::Goto { .. }
                )
            })
        })
    }

    fn possible_register_vars(&mut self, ctx: &InferenceContext<'_>) -> &FxHashSet<NormName> {
        self.possible_register_vars.get_or_insert_with(|| ctx.build_possible_register_vars())
    }
}

impl InferenceResult {
    pub fn type_id_of_expr_in(&self, owner: DefWithBodyId, expr: ExprId) -> Option<TypeId> {
        self.expr_types_by_body.get(&owner)?.get(&expr).copied()
    }

    pub fn type_id_of_binding_in(&self, owner: DefWithBodyId, id: BindingId) -> Option<TypeId> {
        self.binding_types_by_body.get(&owner)?.get(&id).copied()
    }

    pub fn has_diagnostics(&self) -> bool {
        !self.diagnostics.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareNameUse {
    ReadValue,
    AssignmentTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareNameOrigin {
    SelfName,
    FlowLocal,
    UserBinding,
    Builtin,
    FormMember,
    ObjectMember,
    CommonModule,
    GlobalExport,
    ManagerCollection,
    PlatformProperty,
    PlatformSystemEnum,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareNameGap {
    MissingConfigurationRoot,
    UnreadUserGlobalSurface,
    MissingPlatformCatalog,
    UnverifiedPlatformCatalog,
    UnsupportedTargetPlatform,
    MissingImplicitReceiverSurface,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BareNameResolution {
    Resolved { ty: TypeId, origin: BareNameOrigin, availability: hir_def::execution_env::EnvFlags },
    Absent,
    Indeterminate { gaps: Vec<BareNameGap> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BareNameVerdict {
    Resolved,
    Absent,
    Indeterminate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CompileEnvScope {
    // This compact projection records which environments compile a statement, plus the
    // consistent `(env, server_mode)` valuations that admit it.
    definite: hir_def::execution_env::EnvFlags,
    possible: Option<hir_def::execution_env::EnvFlags>,
    server_true: hir_def::execution_env::EnvFlags,
    server_false: hir_def::execution_env::EnvFlags,
    dead_mode: bool,
}

impl CompileEnvScope {
    fn may_overlap(self, other: Self) -> bool {
        if self.dead_mode || other.dead_mode {
            return false;
        }
        let envs_overlap = self.definite.intersects(other.definite)
            || match (self.possible, other.possible) {
                (Some(left), Some(right)) => left.intersects(right),
                _ => true,
            };
        if !envs_overlap {
            return false;
        }
        let both_have_modes = !(self.server_true.is_empty() && self.server_false.is_empty())
            && !(other.server_true.is_empty() && other.server_false.is_empty());
        if both_have_modes {
            self.server_true.intersects(other.server_true)
                || self.server_false.intersects(other.server_false)
        } else {
            true
        }
    }

    fn unknown() -> Self {
        Self {
            definite: hir_def::execution_env::EnvFlags::EMPTY,
            possible: None,
            server_true: hir_def::execution_env::EnvFlags::EMPTY,
            server_false: hir_def::execution_env::EnvFlags::EMPTY,
            dead_mode: false,
        }
    }
}

#[derive(Clone, Copy)]
struct BodyNameOwnership {
    body_binding_shadows: bool,
    scope_sensitive: bool,
    assigned_in_body: bool,
    bodywide_local: bool,
}

#[derive(Default)]
struct BodyCompileScopes {
    server_mode: Option<bool>,
    preproc_choices: Option<FxHashMap<hir_def::LocalRange, bool>>,
    assignments: FxHashMap<NormName, Vec<StmtId>>,
    bindings: FxHashMap<NormName, Vec<StmtId>>,
    statements: FxHashMap<StmtId, CompileEnvScope>,
    has_try: bool,
}

#[derive(Clone, Copy)]
struct PreprocBranchState {
    definite: hir_def::execution_env::EnvFlags,
    possible: hir_def::execution_env::EnvFlags,
    server_true: hir_def::execution_env::EnvFlags,
    server_false: hir_def::execution_env::EnvFlags,
    in_dead_branch: bool,
    in_dead_mode: bool,
}

/// Steps one `#Если`/`#ИначеЕсли`/`#Иначе` chain with a single dead-branch rule
/// shared by pre-pass scope collection and inference traversal.
struct PreprocBranchCursor {
    parent_possible: hir_def::execution_env::EnvFlags,
    parent_has_modes: bool,
    all_prior_modelled: bool,
    parent_dead: bool,
    parent_dead_mode: bool,
    remaining_definite: hir_def::execution_env::EnvFlags,
    remaining_possible: hir_def::execution_env::EnvFlags,
    remaining_server_true: hir_def::execution_env::EnvFlags,
    remaining_server_false: hir_def::execution_env::EnvFlags,
}

impl PreprocBranchCursor {
    fn new(
        parent_definite: hir_def::execution_env::EnvFlags,
        parent_possible: hir_def::execution_env::EnvFlags,
        parent_server_true: hir_def::execution_env::EnvFlags,
        parent_server_false: hir_def::execution_env::EnvFlags,
        parent_dead: bool,
        parent_dead_mode: bool,
    ) -> Self {
        Self {
            parent_possible,
            parent_has_modes: !(parent_server_true.is_empty() && parent_server_false.is_empty()),
            all_prior_modelled: true,
            parent_dead,
            parent_dead_mode,
            remaining_definite: parent_definite,
            remaining_possible: parent_possible,
            remaining_server_true: parent_server_true,
            remaining_server_false: parent_server_false,
        }
    }

    fn enter_in_mode(
        &mut self,
        condition: Option<&hir_def::preproc_condition::PreprocCondition>,
        server: Option<bool>,
    ) -> PreprocBranchState {
        use hir_def::execution_env::EnvFlags;

        let (definite, possible, server_true, server_false, contradiction, modelled) =
            match condition {
                Some(cond) => (
                    cond.narrow_in_mode(&mut self.remaining_definite, server),
                    cond.possible_in_mode(&mut self.remaining_possible, server),
                    cond.possible_branch_in_mode(&mut self.remaining_server_true, true),
                    cond.possible_branch_in_mode(&mut self.remaining_server_false, false),
                    cond.is_contradiction(),
                    cond.is_env_modelled(),
                ),
                // A branch without a lowered condition (broken alignment) poisons
                // the rest of the chain, including `#Иначе`.
                None => {
                    self.remaining_definite = EnvFlags::EMPTY;
                    (
                        EnvFlags::EMPTY,
                        self.remaining_possible,
                        self.remaining_server_true,
                        self.remaining_server_false,
                        false,
                        false,
                    )
                }
            };
        self.all_prior_modelled &= modelled;
        // `contradiction` covers a body whose environment is unknown: a
        // condition false under every valuation of its symbols
        // (`Сервер И Не Сервер`) is dropped whatever the environment.
        let in_dead_branch = self.parent_dead
            || contradiction
            || (!self.parent_possible.is_empty() && possible.is_empty());
        // Track nested server-mode impossibility separately so pre-existing
        // arity diagnostics keep their contract while checked-receiver narrowing
        // skips branches unreachable under every consistent `(env, server)` mode.
        let in_dead_mode = self.parent_dead_mode
            || in_dead_branch
            || (self.parent_has_modes
                && modelled
                && server_true.is_empty()
                && server_false.is_empty());
        PreprocBranchState {
            definite,
            possible,
            server_true,
            server_false,
            in_dead_branch,
            in_dead_mode,
        }
    }

    // A choice is forced only when one exit is impossible in every
    // environment that reaches this condition. Keep both exits otherwise.
    fn record_choice(
        &self,
        range: hir_def::LocalRange,
        branch: PreprocBranchState,
        scopes: &mut BodyCompileScopes,
    ) {
        let rest_dead = self.enter_else().in_dead_branch;
        if rest_dead != branch.in_dead_branch {
            if let Some(choices) = &mut scopes.preproc_choices {
                choices.insert(range, rest_dead);
            }
        }
    }

    fn enter_else(&self) -> PreprocBranchState {
        // `#Иначе` of a dropped branch is live: nothing it follows was
        // compiled, so it takes whatever is left.
        let in_dead_branch = self.parent_dead
            || (!self.parent_possible.is_empty() && self.remaining_possible.is_empty());
        let in_dead_mode = self.parent_dead_mode
            || in_dead_branch
            || (self.parent_has_modes
                && self.all_prior_modelled
                && self.remaining_server_true.is_empty()
                && self.remaining_server_false.is_empty());
        PreprocBranchState {
            definite: self.remaining_definite,
            possible: self.remaining_possible,
            server_true: self.remaining_server_true,
            server_false: self.remaining_server_false,
            in_dead_branch,
            in_dead_mode,
        }
    }
}

fn collect_body_compile_scopes(
    body: &Body,
    stmts: &[StmtIdx],
    state: PreprocBranchState,
    scopes: &mut BodyCompileScopes,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if !state.in_dead_branch {
            scopes.statements.insert(
                stmt_id,
                CompileEnvScope {
                    definite: state.definite,
                    possible: (!state.possible.is_empty()).then_some(state.possible),
                    server_true: state.server_true,
                    server_false: state.server_false,
                    dead_mode: state.in_dead_mode,
                },
            );
        }

        match body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, .. } => {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    let key = NormName::intern(name.as_str());
                    scopes.assignments.entry(key).or_default().push(stmt_id);
                }
            }
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let name = &body.binding_idx(binding).name;
                    scopes
                        .bindings
                        .entry(NormName::intern(name.as_str()))
                        .or_default()
                        .push(stmt_id);
                }
            }
            Stmt::If(if_stmt) => {
                collect_body_compile_scopes(body, &if_stmt.then_branch, state, scopes);
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_body_compile_scopes(body, branch, state, scopes);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_body_compile_scopes(body, branch, state, scopes);
                }
            }
            Stmt::PreprocIf(preproc) => {
                let mut cursor = PreprocBranchCursor::new(
                    state.definite,
                    state.possible,
                    state.server_true,
                    state.server_false,
                    state.in_dead_branch,
                    state.in_dead_mode,
                );
                let branch_state =
                    cursor.enter_in_mode(Some(&preproc.condition), scopes.server_mode);
                cursor.record_choice(preproc.condition_range, branch_state, scopes);
                collect_body_compile_scopes(body, &preproc.then_branch, branch_state, scopes);
                for (idx, (range, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    let branch_state =
                        cursor.enter_in_mode(preproc.elsif_conditions.get(idx), scopes.server_mode);
                    cursor.record_choice(*range, branch_state, scopes);
                    collect_body_compile_scopes(body, branch, branch_state, scopes);
                }
                if let Some(branch) = &preproc.else_branch {
                    let branch_state = cursor.enter_else();
                    collect_body_compile_scopes(body, branch, branch_state, scopes);
                }
            }
            Stmt::While { body: nested, .. } => {
                collect_body_compile_scopes(body, nested, state, scopes);
            }
            Stmt::For { var, body: nested, .. } | Stmt::ForEach { var, body: nested, .. } => {
                let name = &body.binding_idx(*var).name;
                scopes.bindings.entry(NormName::intern(name.as_str())).or_default().push(stmt_id);
                collect_body_compile_scopes(body, nested, state, scopes);
            }
            Stmt::Try { body: protected, except } => {
                scopes.has_try = true;
                collect_body_compile_scopes(body, protected, state, scopes);
                collect_body_compile_scopes(body, except, state, scopes);
            }
            _ => {}
        }
    }
}

fn find_enclosing_stmts_for_targets(
    body: &Body,
    stmts: &[StmtIdx],
    targets: &FxHashSet<ExprId>,
    out: &mut FxHashMap<ExprId, StmtId>,
) {
    for &stmt_idx in stmts {
        if out.len() == targets.len() {
            return;
        }
        let stmt_id = StmtId::from_idx(stmt_idx);
        match body.stmt_idx(stmt_idx) {
            Stmt::Expr(expr) => find_target_exprs(body, *expr, stmt_id, targets, out),
            Stmt::Assign { target, value } => {
                find_target_exprs(body, *target, stmt_id, targets, out);
                find_target_exprs(body, *value, stmt_id, targets, out);
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    find_target_exprs(body, *expr, stmt_id, targets, out);
                }
            }
            Stmt::Execute { expr } => find_target_exprs(body, *expr, stmt_id, targets, out),
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                find_target_exprs(body, *event, stmt_id, targets, out);
                find_target_exprs(body, *handler, stmt_id, targets, out);
            }
            Stmt::If(if_stmt) => {
                find_target_exprs(body, if_stmt.condition, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, &if_stmt.then_branch, targets, out);
                for (cond, branch) in if_stmt.elsif_branches.iter() {
                    find_target_exprs(body, *cond, stmt_id, targets, out);
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
            }
            Stmt::PreprocIf(preproc) => {
                find_enclosing_stmts_for_targets(body, &preproc.then_branch, targets, out);
                for (_, _, branch) in preproc.elsif_branches.iter() {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
                if let Some(branch) = &preproc.else_branch {
                    find_enclosing_stmts_for_targets(body, branch, targets, out);
                }
            }
            Stmt::While { condition, body: nested } => {
                find_target_exprs(body, *condition, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::For { from, to, body: nested, .. } => {
                find_target_exprs(body, *from, stmt_id, targets, out);
                find_target_exprs(body, *to, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::ForEach { collection, body: nested, .. } => {
                find_target_exprs(body, *collection, stmt_id, targets, out);
                find_enclosing_stmts_for_targets(body, nested, targets, out);
            }
            Stmt::Try { body: protected, except } => {
                find_enclosing_stmts_for_targets(body, protected, targets, out);
                find_enclosing_stmts_for_targets(body, except, targets, out);
            }
            Stmt::VarDecl { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
    }
}

fn find_target_exprs(
    body: &Body,
    expr: ExprIdx,
    stmt_id: StmtId,
    targets: &FxHashSet<ExprId>,
    out: &mut FxHashMap<ExprId, StmtId>,
) {
    if out.len() == targets.len() {
        return;
    }
    let expr_id = ExprId::from_idx(expr);
    if targets.contains(&expr_id) {
        out.entry(expr_id).or_insert(stmt_id);
    }
    match body.expr_idx(expr) {
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => {}
        Expr::BinaryOp { lhs, rhs, .. } => {
            find_target_exprs(body, *lhs, stmt_id, targets, out);
            find_target_exprs(body, *rhs, stmt_id, targets, out);
        }
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => {
            find_target_exprs(body, *expr, stmt_id, targets, out);
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            find_target_exprs(body, *condition, stmt_id, targets, out);
            find_target_exprs(body, *then_expr, stmt_id, targets, out);
            find_target_exprs(body, *else_expr, stmt_id, targets, out);
        }
        Expr::Call { callee, args } => {
            find_target_exprs(body, *callee, stmt_id, targets, out);
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
        Expr::MethodCall { receiver, args, .. } => {
            find_target_exprs(body, *receiver, stmt_id, targets, out);
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
        Expr::Index { base, index } => {
            find_target_exprs(body, *base, stmt_id, targets, out);
            find_target_exprs(body, *index, stmt_id, targets, out);
        }
        Expr::Field { base, .. } => {
            find_target_exprs(body, *base, stmt_id, targets, out);
        }
        Expr::New { args, .. } | Expr::Array(args) => {
            for &arg in args.iter() {
                find_target_exprs(body, arg, stmt_id, targets, out);
            }
        }
    }
}

fn collect_dead_stmts_in_order(
    body: &Body,
    stmts: &[StmtIdx],
    live_scopes: &FxHashMap<StmtId, CompileEnvScope>,
    dead: &mut Vec<StmtId>,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if !live_scopes.contains_key(&stmt_id) {
            dead.push(stmt_id);
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                collect_dead_stmts_in_order(body, &if_stmt.then_branch, live_scopes, dead);
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
            }
            Stmt::PreprocIf(preproc) => {
                collect_dead_stmts_in_order(body, &preproc.then_branch, live_scopes, dead);
                for (_, _, branch) in preproc.elsif_branches.iter() {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
                if let Some(branch) = &preproc.else_branch {
                    collect_dead_stmts_in_order(body, branch, live_scopes, dead);
                }
            }
            Stmt::While { body: nested, .. }
            | Stmt::For { body: nested, .. }
            | Stmt::ForEach { body: nested, .. } => {
                collect_dead_stmts_in_order(body, nested, live_scopes, dead);
            }
            Stmt::Try { body: protected, except } => {
                collect_dead_stmts_in_order(body, protected, live_scopes, dead);
                collect_dead_stmts_in_order(body, except, live_scopes, dead);
            }
            _ => {}
        }
    }
}

fn collect_property_out_targets(body: &Body) -> FxHashSet<NormName> {
    let mut out = FxHashSet::default();
    for (expr_id, _) in body.exprs_iter() {
        if let Some((_, output, _)) =
            crate::structure_keys::property_out_arg(body, expr_id.to_idx())
        {
            out.insert(NormName::intern(output.as_str()));
        }
    }
    out
}

/// The receiver a bare name implicitly hangs off in the module being inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ImplicitSelfSurface {
    /// The module has no implicit receiver, so the bare cascade is the whole story.
    None,
    Receiver(TypeId),
    /// A receiver this crate types only for member access, not as a value: its
    /// surface is the methods the platform catalog lists under these type names.
    PlatformTypes(Vec<&'static str>),
    /// The module of an ORDINARY form: the form type and its extensions, then the
    /// platform type of the object the form's MAIN ATTRIBUTE holds and the methods
    /// that object's module declares. The owner comes from the attribute, not from
    /// the form's path: a universal-report form lives under one report while its
    /// main attribute is an object of another.
    OrdinaryForm {
        types: Vec<&'static str>,
        owner: (bsl_metadata::MdoType, Name),
    },
    /// The module of an ordinary form whose main attribute is a LIST, a register's
    /// record set / record manager, or gives only the sidecar's own surface (`OwnOnly`)
    /// rather than an object. Only bare READS are judged against it: a bare call keeps
    /// its earlier verdict (silent), exactly as for `Unreadable`, and no object module
    /// is consulted.
    OrdinaryFormRead {
        types: Vec<&'static str>,
        main: crate::form_self::OrdinaryFormReadMain,
    },
    /// An implicit receiver exists but its surface cannot be produced — a gap, not
    /// an absence.
    Unreadable,
}

fn ordinary_read_surface(main: crate::form_self::OrdinaryFormReadMain) -> ImplicitSelfSurface {
    ImplicitSelfSurface::OrdinaryFormRead {
        types: crate::form_self::ordinary_form_self_types(),
        main,
    }
}

/// Global functions the platform still compiles although neither its help nor the
/// bundled catalog lists them: 8.2-era names kept for compatibility. Checked live on
/// 8.3.17.1549 and 8.3.27.2214 (compatibility mode 8.3.17), external data processors
/// built with 8.3.17:
/// - `КодЛокализации()` / `LocaleCode()` compiles on the server and in the thick
///   client and returns the infobase locale ("ru_UA");
/// - `УстановитьЗаголовокПриложения()`, `ПолучитьЗаголовокПриложения()` and their
///   English spellings compile in a thin-client form module;
/// - `УстановитьЗаголовокСистемы()`, `ПолучитьЗаголовокСистемы()` compile in the
///   thick client of an ordinary application (not on the server; the guessed English
///   spellings `SetSystemTitle` / `GetSystemTitle` compile nowhere and are left out).
///
/// Typical configurations call every one of them, so a bare call of one is never
/// reported absent, in whatever environment. Silence only: the call keeps the type it
/// had.
const UNDOCUMENTED_PLATFORM_GLOBALS: &[&str] = &[
    "КодЛокализации",
    "LocaleCode",
    "УстановитьЗаголовокПриложения",
    "SetApplicationCaption",
    "ПолучитьЗаголовокПриложения",
    "GetApplicationCaption",
    "УстановитьЗаголовокСистемы",
    "ПолучитьЗаголовокСистемы",
];

fn is_undocumented_platform_global(name: &str) -> bool {
    UNDOCUMENTED_PLATFORM_GLOBALS.iter().any(|global| global.to_lowercase() == name.to_lowercase())
}

fn object_platform_type_name(mdo_type: bsl_metadata::MdoType) -> Option<&'static str> {
    hir_def::ty::MetadataKind::object_kind_for(mdo_type)
        .and_then(|kind| kind.platform_prefix().or_else(|| kind.bare_platform_type()))
}

fn implicit_receiver_platform_type_name(db: &dyn TypeKernelDb, ty: TypeId) -> Option<String> {
    let name = match db.lookup_type(ty) {
        TypeKind::ThisObject { owner, .. } => object_platform_type_name(owner.mdo_type)?,
        TypeKind::ThisManager { owner, .. } => owner.mdo_type.manager_type_prefix()?,
        TypeKind::MetadataRef(facet) => {
            facet.kind.platform_prefix().or_else(|| facet.kind.bare_platform_type())?
        }
        TypeKind::MetadataObject(facet) => {
            facet.kind.platform_prefix().or_else(|| facet.kind.bare_platform_type())?
        }
        TypeKind::ObjectManager(facet) => facet.mdo.manager_type_prefix()?,
        TypeKind::PlatformObject(facet) => return Some(facet.name.clone()),
        _ => return None,
    };
    Some(name.to_owned())
}

/// Whether the overlays attest ONE member surface of `name` as complete. A verdict asks
/// about the surface it rests on and no other: a type attested for its methods alone
/// (a form, whose properties are open) must still let a bare call be judged.
fn platform_member_surface_is_complete(
    data: &bsl_platform::PlatformData,
    name: &str,
    surface: MemberSurface,
) -> bool {
    data.platform_type_member_surface_verified(name, surface)
}

/// Whether every named type is known to the platform AND attested for `surface`. One
/// unattested candidate keeps the whole set a gap: it may be the one that owns the name.
fn platform_types_surface_attested(
    data: &bsl_platform::PlatformData,
    names: &[&str],
    surface: MemberSurface,
) -> bool {
    names.iter().all(|name| {
        data.get_type(name).is_some() && platform_member_surface_is_complete(data, name, surface)
    })
}

/// Whether a standalone `TypeKind::PlatformObject` named `name` has an attested
/// closed `surface` in `platform`.
///
/// Bare metadata-kind prefixes (`СправочникОбъект`, `CatalogObject`),
/// placeholder-suffixed corpus families (`СправочникОбъект.<Имя справочника>`),
/// extension targets (`Форма`, `ФормаКлиентскогоПриложения`, form controls with
/// extension families), and extension types themselves attest only their own
/// extracted platform records for composite / implicit-receiver checks; a
/// standalone `PlatformObject` of such a type does not carry configuration
/// metadata, mixed-in extensions, or form module exports, and is never a closed
/// receiver.
fn platform_object_surface_is_closed(
    platform: &bsl_platform::PlatformData,
    name: &str,
    surface: MemberSurface,
) -> bool {
    let Some(platform_ty) = platform.get_type(name) else {
        return false;
    };
    if platform_ty.is_templated()
        || platform_ty.is_extension_target()
        || platform_ty.is_extension_type()
        || matches!(
            platform_ty.english_name.as_str(),
            "ReportObject" | "ExternalDataProcessor" | "ExternalReport"
        )
    {
        return false;
    }
    platform.platform_type_member_surface_verified(name, surface)
        && !platform.is_ambiguous_type_name(name)
}

fn classify_bare_name_miss(
    mut gaps: Vec<BareNameGap>,
    platform_status: bsl_platform::PlatformCatalogStatus,
) -> BareNameResolution {
    match platform_status {
        bsl_platform::PlatformCatalogStatus::Missing => {
            gaps.push(BareNameGap::MissingPlatformCatalog)
        }
        bsl_platform::PlatformCatalogStatus::Unverified => {
            gaps.push(BareNameGap::UnverifiedPlatformCatalog)
        }
        bsl_platform::PlatformCatalogStatus::UnsupportedTarget => {
            gaps.push(BareNameGap::UnsupportedTargetPlatform)
        }
        bsl_platform::PlatformCatalogStatus::Complete => {}
    }

    if gaps.is_empty() {
        BareNameResolution::Absent
    } else {
        BareNameResolution::Indeterminate { gaps }
    }
}

/// What made the platform take the presentation of a reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefPresentationCause {
    /// `Строка(ссылка)`.
    Cast,
    /// `+` with a string operand.
    Concat,
    /// A platform global that prints its argument (`Сообщить`, `СтрШаблон`).
    Call { name: Name },
}

/// The implicit database operation a typed expression may perform in a loop body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplicitDatabaseReadKind {
    RefAttribute { field: Name },
    RefPresentation { cause: RefPresentationCause },
    ManagerFind { method: Name },
}

/// Why an argument count is refused more narrowly than the platform signature says: the project's
/// minimum platform predates the parameter that would take the extra argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgCountVersionLimit {
    pub parameter: smol_str::SmolStr,
    pub introduced: smol_str::SmolStr,
    pub minimum: bsl_platform::PlatformVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferenceDiagnostic {
    /// A static performance candidate, not a count of SQL queries at runtime.
    ImplicitDatabaseRead {
        expr: ExprId,
        kind: ImplicitDatabaseReadKind,
    },

    UnresolvedName {
        expr: ExprId,
        name: Name,
    },

    UnresolvedMethodCall {
        expr: ExprId,
        receiver_name: Name,
        method_name: Name,
        kind: UnresolvedMethodKind,
    },

    /// A bare `Имя(...)` — no receiver — whose name is owned by nothing: not a
    /// method of this module, not a method of the module's implicit receiver, not
    /// an export of a global common or application module, not a platform global.
    /// Separate from [`InferenceDiagnostic::UnresolvedMethodCall`], which always
    /// names the receiver the method was looked for on; there is no receiver here.
    ///
    /// Reported only on the `Absent` verdict of the bare-name cascade, so a miss
    /// under any [`BareNameGap`] says nothing.
    UnresolvedBareCall {
        expr: ExprId,
        name: Name,
    },

    MismatchedArgCount {
        call_expr: ExprId,
        required_count: usize,
        total_count: usize,
        found: usize,
        /// Set when `total_count` was lowered by the project's minimum platform.
        version_limit: Option<ArgCountVersionLimit>,
    },

    TypeMismatch {
        expr: ExprId,
        expected: TypeId,
        actual: TypeId,
        from_doc_comment: bool,
    },

    /// A known writable platform property rejects part of the assigned value's type.
    PropertyAssignmentTypeMismatch {
        expr: ExprId,
        expected: TypeId,
        actual: TypeId,
    },

    UnresolvedField {
        expr: ExprId,
        receiver_ty: TypeId,
        field_name: Name,
    },

    /// The string literal a platform function takes as a metadata path
    /// (`Тип("СправочникСсылка.X")`, `ПредопределенноеЗначение("Перечисление.X.Y")`,
    /// `ОткрытьФорму("Справочник.X.ФормаСписка")`) names an object or a predefined
    /// value the configuration does not have. `expr` is the literal itself.
    UnresolvedMetadataPath {
        expr: ExprId,
        missing: crate::metadata_path::MissingMetadata,
    },

    ReadOnlyPropertyAssignment {
        lhs: ExprId,
        receiver_ty: TypeId,
        field_name: Name,
    },

    /// Assignment to a bare Global-context property (`Справочники = …`). The
    /// platform refuses the write and declares no local, so the statement has no
    /// effect a reader could rely on — and the name keeps denoting the global.
    GlobalPropertyNotWritable {
        lhs: ExprId,
        name: Name,
    },

    DeprecatedPlatformMember {
        expr: ExprId,
        type_name: Name,
        member_name: Name,
        is_property: bool,
    },

    RedundantAccessToObjectTwoLevel {
        expr: ExprId,
        module: Name,
    },

    MissedRequiredParameterCommonModule {
        expr: ExprId,
        callee: Name,
        module: Name,
        args: Vec<bool>,
    },

    /// A manager-module call missing a required parameter. Mirrors
    /// `MissedRequiredParameterCommonModule`: inference decides that the chain IS a
    /// manager call (which the ownership verdict settles), the adapter reads the
    /// signature and names what is missing.
    MissedRequiredParameterManagerModule {
        expr: ExprId,
        callee: Name,
        mdo_type: Name,
        mdo_name: Name,
        args: Vec<bool>,
    },

    /// `Справочники.Товары.Метод()` written INSIDE the manager module of `Товары`:
    /// the object is already the module's own, so the chain is a detour. Decided here
    /// and not in lowering, because it takes the ownership verdict — a module variable
    /// named `Справочники` makes the same three tokens something else entirely, and
    /// lowering cannot know that.
    RedundantAccessToObjectThreeLevel {
        expr: ExprId,
        mdo_type: Name,
        mdo_name: Name,
    },

    /// A resolved platform member the catalog dates later than the project's
    /// minimum platform release. A bare global call then breaks compilation of the
    /// module on that release («Процедура или функция с указанным именем не
    /// определена», checked live on 8.3.17); a member of a typed value is late-bound
    /// and fails when executed. Raised only when `min_platform_version` is set and
    /// the member's version is known.
    PlatformMemberNewerThanMinVersion {
        expr: ExprId,
        name: Name,
        introduced: bsl_platform::PlatformVersion,
        minimum: bsl_platform::PlatformVersion,
    },

    /// A platform name the configuration's compatibility mode hides: below
    /// `visible_from` the platform does not see it at all, whatever its release. A
    /// global then breaks compilation of the module («Процедура или функция с
    /// указанным именем не определена», «Переменная не определена»); the one hidden
    /// type member (`Запрос.ТребуемаяАктуальностьДанных`) fails when executed. Raised
    /// only when the mode is known (setting or `Configuration.xml`).
    PlatformMemberHiddenByCompatibilityMode {
        expr: ExprId,
        name: Name,
        mode: bsl_platform::PlatformVersion,
        visible_from: bsl_platform::PlatformVersion,
    },

    /// `Новый <Имя>` names a type the platform does not have. The platform
    /// refuses to compile the whole module on it («Тип не определен»). `expr` is
    /// the constructor expression.
    UnknownTypeInNew {
        expr: ExprId,
        name: Name,
    },

    /// A resolved platform member is not available in some of the execution
    /// environments this body runs in (`missing` — the EDT-style
    /// "[Web client]" qualifier set).
    UnavailableInEnvironment {
        expr: ExprId,
        name: Name,
        member_kind: EnvMemberKind,
        missing: hir_def::execution_env::EnvFlags,
    },

    /// User code (a common module or a same-module method) is called from an
    /// execution environment it is not compiled for: a server-only common
    /// module without `ВызовСервера` called from client code, or a
    /// `&НаКлиенте` form method called from server-side code.
    ModuleAccessibility {
        expr: ExprId,
        name: Name,
        callee_kind: EnvCalleeKind,
        missing: hir_def::execution_env::EnvFlags,
    },
    /// A call the security registry guards, already judged by who owns the
    /// name: a bare call only when nothing in the workspace shadows it, a
    /// qualified one only when the receiver is a declared owner. Platform types
    /// spell methods like the guarded ones without doing what they do, so the
    /// spelling alone never decides. The category travels as data — the
    /// diagnostic code is picked by the projection, not by this crate.
    GuardedCall {
        expr: ExprId,
        category: bsl_platform::security::Category,
    },
    /// A read of an implicit local that some executable path reaches with no
    /// assignment to it; `path` names what that path does.
    UninitializedRead {
        expr: ExprId,
        name: Name,
        path: UninitializedPath,
    },
}

/// The kind of path on which a read finds its variable unassigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UninitializedPath {
    /// The first pass of the enclosing loop: only assignments made on later
    /// passes reach the read.
    FirstIteration,
    /// The loop before the read may run zero times.
    LoopNotRun,
    /// A branch of an `Если` before the read assigns nothing.
    Branch,
    OtherPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvMemberKind {
    Method,
    Property,
    GlobalFunction,
    GlobalProperty,
    GlobalVariable,
    Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvCalleeKind {
    CommonModule,
    LocalMethod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedMethodKind {
    MethodNotFound,
    MethodNotExport,
    /// `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` in a form module reaches a
    /// method of the module that is not exported: the platform exposes only
    /// exported methods through the self reference.
    SelfMethodNotExport,
    /// A body of the callee module exists but could not be read. Travels as a
    /// resolution outcome only: the call is left undiagnosed, because everything
    /// that could be said about it would be said about the wrong file.
    BodyUnread,
    ReceiverNotResolved,
    /// The receiver root is proven absent. IDE dispatch keeps this legacy
    /// fallback only while the replacement `UnresolvedName` rule is disabled.
    ReceiverNameAbsent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgBinding {
    pub owner: DefWithBodyId,

    pub call_expr: ExprId,

    pub args: Vec<ExprId>,

    pub candidate: CandidateCallBinding,

    /// The call sits in a `#Если` branch no environment of the body compiles
    /// (`InferenceContext::in_dead_branch`). The binding still answers
    /// resolution readers; the argument judgement leaves it alone, because the
    /// platform drops such a branch before it could check a single argument.
    pub in_dead_branch: bool,
    /// The project's minimum platform release the candidates were judged against, if any.
    pub min_platform: Option<bsl_platform::PlatformVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateCallBinding {
    pub candidates: crate::call_resolution::CallCandidateSet,

    pub resolution: crate::call_resolution::CallResolution,
}

#[derive(Debug, Clone, Copy)]
struct GlobalCallableVariant {
    method: hir_def::MethodId,
    host: hir_def::resolver::GlobalExportHost,
}

#[derive(Debug, Clone)]
struct GlobalCallableExport {
    variants: Vec<GlobalCallableVariant>,
}

#[derive(Debug, Clone, Copy)]
struct GlobalReadableExport {
    availability: hir_def::execution_env::EnvFlags,
}

pub struct InferenceContext<'db> {
    db: &'db dyn HirDatabase,

    /// File whose configuration/metadata/cross-module context governs resolution.
    /// Changed effective bodies compile as the extension; copied base bodies and
    /// top-level code keep the base context. Same-module declarations retain their
    /// original identities through `local_symbols`.
    context_file_id: FileId,

    /// Effective module's symbol tree, present only when inferring a spliced
    /// `&ИзменениеИКонтроль` module. `None` for every ordinary module, in which case
    /// same-module lookups go to the declarations of `ModuleId{context_file_id}` by
    /// name, one memo per declaration.
    local_symbols: Option<Arc<ModuleInterface>>,

    /// The extension module an effective `&ИзменениеИКонтроль` module was spliced from,
    /// present for the bodies the extension compiles — the `&ИзменениеИКонтроль` methods,
    /// whose `#Вставка` code and kept base lines both run in the extension — and `None` for
    /// the base module's top-level code, which the extension does not contain. A same-module
    /// name that misses in `local_symbols` (the base's methods) retries against this
    /// module's own declarations. Distinct from `weaving_base`, whose
    /// meaning is "the base module" and which gates base-only behaviour.
    effective_extension: Option<hir_def::ModuleId>,

    /// Effective return types of the module's own methods, keyed by `MethodId.local_id`,
    /// present only on the SECOND pass of effective inference. A bare same-module call to
    /// a `&ИзменениеИКонтроль` target must see its *changed* body's return, not the base
    /// body's (which `materialise_signature_enriched` would re-derive via the base-keyed
    /// `method_return_type_query`). `None` for ordinary modules and the first effective
    /// pass → byte-identical default behavior.
    local_effective_returns: Option<Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>>>,

    /// Paired base module of a configuration-*extension* module, present only when
    /// inferring an extension module's OWN bodies under weaving (`&Вместо`/`&Перед`/
    /// `&После`). A bare same-module call/variable that misses in the extension's own
    /// symbols retries against this base module (the extension shadows the base). `None`
    /// for ordinary and effective modules → byte-identical default resolution.
    weaving_base: Option<hir_def::ModuleId>,

    /// Return type a bare `ПродолжитьВызов(...)` / `ProceedWithCall(...)` call yields in this
    /// body, present only when inferring a `&Вместо` (Around) interceptor under weaving. The
    /// call invokes the original base method `M`, so its result is `M`'s return type, not the
    /// platform global `ПродолжитьВызов`'s generic return. `None` for ordinary, effective,
    /// `&Перед`/`&После`, and module-code bodies → byte-identical platform-default typing.
    proceed_return: Option<TypeId>,

    /// Arity `(required_count, total_count)` of the base method a bare `ПродолжитьВызов(...)`
    /// re-enters, present only when inferring a `&Вместо` (Around) interceptor under weaving.
    /// The call must pass a valid argument count for the base method; unlike
    /// [`Self::proceed_return`] this is set whenever the base method resolves (a procedure base
    /// has no informative return but its arity is still checked). `None` everywhere else.
    proceed_arity: Option<(usize, usize)>,

    owner: DefWithBodyId,

    body: Arc<Body>,

    /// The flow inputs of `body`, shared by every analysis this inference runs
    /// over it.
    flow: BodyFlow,

    /// Query facts need a reaching-definitions solve. A reader that must not run
    /// that solve outside its own budget defers them; `finish` then returns no
    /// facts and marks them incomplete instead of presenting an empty answer.
    query_facts_deferred: bool,

    /// The same rule for every reaching-definitions read inference itself makes.
    /// When deferred, such a read answers unknown and records that the result
    /// depends on a solve this inference did not run.
    reaching_defs_deferred: bool,
    reaching_defs_skipped: Cell<bool>,
    reaching_defs_work_remaining: Cell<usize>,
    reaching_defs_work_spent: Cell<usize>,
    reaching_defs_since_cancel: Cell<usize>,

    return_expr_ids: Vec<ExprId>,

    /// The user methods a call resolved to, keyed by the call's callee expression. The type of
    /// such a call is the declared one, or the union of the types the body returns; whether the
    /// call may yield a value outside it is asked of the methods when a verdict needs it.
    user_call_targets: FxHashMap<ExprId, Vec<hir_def::MethodId>>,

    var_types: FxHashMap<NormName, TypeId>,

    /// Locals whose latest write in walk order carried no type (an unknown value, or
    /// `Для Каждого` over a collection whose element is unknown) while `var_types` still
    /// holds an older one. A read answers `Unknown` for them: the older type no longer
    /// describes the value, and checks made against it accused valid code. `var_types`
    /// itself keeps the older type so the exported per-body summary does not change.
    reset_vars: rustc_hash::FxHashSet<NormName>,

    /// Nesting depth of active `infer_if_stmt` branch bodies whose local writes
    /// are recorded in `branch_write_log` for rollback and live-branch merge.
    branch_write_depth: u32,
    branch_write_log: Vec<branch_flow::BranchWriteEntry>,

    implicit_locals: FxHashMap<String, ImplicitLocalInfo>,

    assigned_var_names: rustc_hash::FxHashSet<NormName>,

    /// Every bare assignment target anywhere in the body, collected once so a
    /// global read can skip CFG/reaching-definitions unless shadowing is possible.
    assignment_target_names: rustc_hash::FxHashSet<NormName>,

    /// Memoised `bare_global_name_claim` verdicts. That lookup reaches past the
    /// body into the module and the workspace while the body itself does not
    /// change during a run, and the same collection root recurs throughout a
    /// body, so it is asked once per name.
    shadowed_root_names: FxHashMap<NormName, bool>,

    binding_types: FxHashMap<BindingId, TypeId>,

    expr_types: FxHashMap<ExprId, TypeId>,

    /// Sparse environment facts for notify-description constructors.
    notify_constructor_environments: FxHashMap<ExprId, NotifyConstructorEnvironment>,

    /// Effective/weaving bodies use source declarations whose runtime environment
    /// differs from the inference context's deliberately disabled availability checks.
    routed_env: Option<RoutedEnv>,

    diagnostics: Vec<InferenceDiagnostic>,

    loop_depth: u32,
    implicit_database_reads: rustc_hash::FxHashSet<ExprId>,

    /// Bare path expressions used as assignment targets. They keep normal type
    /// inference, but an absent name in this position is never diagnostic.
    assignment_targets: rustc_hash::FxHashSet<ExprId>,

    /// Exact bare-root verdicts keyed by the root expression. Qualified-call
    /// dispatch consumes the same verdict so an absent root is not also reported
    /// as `UnresolvedMethodCall::ReceiverNotResolved`.
    bare_name_verdicts: FxHashMap<ExprId, BareNameVerdict>,

    /// Every bare assignment and body binding, with the compile environments of its statement.
    body_assignment_stmts: FxHashMap<NormName, Vec<StmtId>>,
    body_binding_stmts: FxHashMap<NormName, Vec<StmtId>>,
    /// Deduplicated compile scopes per assigned/bound name (typically 1 entry) so hot
    /// bare-name ownership checks stay O(1) even when a local is reassigned thousands of times.
    body_assignment_scopes: FxHashMap<NormName, Vec<Option<CompileEnvScope>>>,
    body_binding_scopes: FxHashMap<NormName, Vec<Option<CompileEnvScope>>>,
    param_names: FxHashSet<NormName>,
    body_binding_scope_stmts: FxHashMap<BindingId, StmtId>,
    body_stmt_scopes: FxHashMap<StmtId, CompileEnvScope>,
    proceed_base: Option<hir_def::MethodId>,
    /// Lazily built dense `ExprId -> Option<StmtId>` table (matches `Body::enclosing_stmt`).
    expr_enclosing_stmt: std::cell::OnceCell<Box<[Option<StmtId>]>>,
    /// Lazily built set of names declared as bindings or directly assigned in this body.
    body_written_names: std::cell::OnceCell<FxHashSet<NormName>>,
    /// Lazily built index of `Для` / `Для Каждого` loop statements per loop variable name.
    body_loop_vars: std::cell::OnceCell<FxHashMap<NormName, Vec<StmtIdx>>>,
    /// Whether the body contains any `Попытка` statement (and therefore may have
    /// possible-failure exception edges not crossed by plain reaching definitions).
    body_has_try: bool,
    /// Per-body caches for executable CFG reachability used by [`Self::handler_receives_write`].
    live_cfg_vertices: Option<FxHashSet<cfg::NodeIndex>>,
    reaching_cfg_vertices: FxHashMap<cfg::NodeIndex, FxHashSet<cfg::NodeIndex>>,

    /// Bare path answers are recorded once for all consumers that receive an ExprId.
    bare_name_resolutions: FxHashMap<ExprId, (BareNameOrigin, TypeId)>,
    /// Bare reads whose resolution stopped on an incomplete surface. A consumer that
    /// would otherwise report a proven-foreign verdict must read this uncertainty.
    indeterminate_bare_reads: FxHashSet<ExprId>,
    /// Semantic ownership verdicts for assignment targets, including surface gaps.
    assignment_target_resolutions: FxHashMap<ExprId, BareNameResolution>,
    /// Assignment targets the platform refuses to rebind (unwritable global-context
    /// properties and read-only form-self properties). Narrowing reads this fact
    /// directly instead of scraping diagnostics.
    rejected_assignment_targets: FxHashSet<ExprId>,

    /// Bare reads the cascade resolved as a local of this body; only these are
    /// judged by the definite-initialization check.
    local_reads: FxHashSet<ExprId>,

    /// Calls whose callee module has a body that exists but could not be read.
    /// Resolution carries on past it, so the receiver keeps whatever type its
    /// platform surface gives; what is barred is any later verdict that the call
    /// is unresolved, which would be filed against the calling file.
    calls_with_unread_target: rustc_hash::FxHashSet<ExprId>,
    /// Method-call receivers whose type an enclosing `ТипЗнч(Х) = Тип("Т")` branch fixed,
    /// with the type it fixed them to (unknown when `Т` names nothing resolvable).
    checked_receivers: FxHashMap<ExprId, TypeId>,

    call_arg_bindings: Vec<CallArgBinding>,

    /// Execution environments this body runs in (module base ∩ compilation
    /// directive). Empty = unknown → availability checks are skipped.
    body_env: hir_def::execution_env::EnvFlags,

    /// Environments availability diagnostics may report on
    /// ([`EnvOptions::checked_environments`]) — the missing set is clipped to
    /// this mask, keeping opt-in environments (external connection, mobile)
    /// out of default verdicts.
    checked_env: hir_def::execution_env::EnvFlags,

    /// The statement walk is inside a `#Если` branch that nothing proves compiled:
    /// either it leaves no environment of a known body, or the body's environment
    /// is unknown (an empty [`Self::body_env`], as in effective and weaving bodies),
    /// so the branch may be compiled nowhere.
    in_uncompiled_branch: bool,

    /// Environments that may compile the statement walk's position: unlike
    /// [`Self::body_env`], those an enclosing condition could not decide stay
    /// in. Empty = unknown, unless [`Self::in_dead_branch`] holds.
    possible_env: hir_def::execution_env::EnvFlags,
    /// Environments compatible with `Сервер = true` / `Сервер = false` at the current statement.
    possible_server_true: hir_def::execution_env::EnvFlags,
    possible_server_false: hir_def::execution_env::EnvFlags,

    /// The statement walk is inside a `#Если` branch, or a method under a
    /// module-level one, that every environment of a known body decidably
    /// skips. Narrower than [`Self::in_uncompiled_branch`]: an unknown body
    /// environment or an undecidable condition may still compile the branch.
    in_dead_branch: bool,
    /// Like [`Self::in_dead_branch`], also true when nested preprocessor conditions leave no
    /// consistent `(env, server)` compilation mode (e.g. `#Если Не Сервер` under `#Если Сервер`).
    in_dead_mode: bool,

    /// See [`BodyInferenceResult::owner_is_dead`].
    owner_is_dead: bool,

    /// Statements walked while [`Self::in_uncompiled_branch`] held.
    uncompiled_stmts: Vec<StmtId>,

    /// Statements walked while [`Self::in_dead_branch`] held.
    dead_stmts: Vec<StmtId>,

    /// The project's `min_platform_version`, parsed once per body; `None` turns
    /// the min-platform check off entirely.
    min_platform: Option<bsl_platform::PlatformVersion>,

    /// The configuration's compatibility mode, parsed once per body; `None` (no
    /// mode known, or `DontUse`) turns the compatibility-mode check off.
    compat_mode: Option<bsl_platform::PlatformVersion>,

    /// Lazily-built, usage-aware user global surface. Both maps are constructed
    /// together so global modules are enumerated at most once per inference run.
    global_exports: Option<Arc<FxHashMap<NormName, GlobalCallableExport>>>,
    global_read_exports: Option<Arc<FxHashMap<NormName, GlobalReadableExport>>>,
    torn_exports: Vec<NormName>,
    /// An existing visible global body was unread, so call shadowing cannot be
    /// decided without guessing. Missing configuration/index coverage still bars
    /// absence diagnostics, but preserves the historical positive platform-call
    /// fallback used by config-less editor buffers.
    global_surface_partly_unknown: bool,
    global_surface_incomplete: bool,

    /// Per-body literal `Структура` shapes (keys built via `Новый Структура` / `.Вставить`), keyed
    /// by lowercased local name. Collected once at the start of [`Self::infer_all`] and used to
    /// enrich a structure local's type with its keys on each read. Empty for bodies with no such
    /// construction → byte-identical default typing. See [`crate::structure_keys`].
    structure_shapes: FxHashMap<String, crate::structure_keys::StructureShape>,

    /// Literal-key `Соответствие` facts of the body; `None` when the `mapKeyTypes` profile is off
    /// or the body never reads a map by a literal key. See [`crate::map_keys`].
    map_key_facts: Option<crate::map_keys::MapKeyFacts>,

    /// Physical-flag accessibility verdict per callee common module, so a body
    /// calling the same module many times reads its metadata once instead of
    /// recording a salsa dependency per call. `None` — not a common module
    /// (skip); `Some((env, server_call))` — feed the environment compare.
    callee_module_env: FxHashMap<FileId, Option<(hir_def::execution_env::EnvFlags, bool)>>,

    /// [`method_body_env`] per same-module callee, for the local cross-directive
    /// accessibility check.
    local_callee_env: FxHashMap<hir_def::MethodKey, hir_def::execution_env::EnvFlags>,

    /// Calls met in the walk, with whether a loop body enclosed them, for
    /// [`Self::query_facts`] to judge once every type of the body is known. A branch
    /// [`Self::in_dead_branch`] holds for is left out.
    query_call_sites: Vec<(ExprId, bool)>,

    /// The path under inference is the callee of a bare call, not a value read.
    /// The cascade still classifies the name as a value — a method is not one —
    /// but `UnresolvedName` must stay silent when the call channel already leaves
    /// that callee undiagnosed. A value read of the same spelling
    /// (`Значение = ЭтоНовый`) keeps the diagnostic.
    reading_bare_call_callee: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NotifyConstructorEnvironment {
    definite: hir_def::execution_env::EnvFlags,
    possible: hir_def::execution_env::EnvFlags,
    available: hir_def::execution_env::EnvFlags,
}

impl NotifyConstructorEnvironment {
    pub(crate) fn registration_envs(
        self,
    ) -> (hir_def::execution_env::EnvFlags, hir_def::execution_env::EnvFlags) {
        let definite = self.definite & self.available;
        let possible = if self.definite.is_empty() && self.possible.is_empty() {
            self.available
        } else {
            self.possible & self.available
        };
        (definite, possible)
    }

    pub(crate) fn may_be_available(self) -> bool {
        self.definite.intersects(self.available)
            || self.possible.intersects(self.available)
            // Empty body masks mean unknown, unless the constructor itself is unavailable.
            || self.definite.is_empty()
                && self.possible.is_empty()
                && !self.available.is_empty()
    }
}

// Keep the infobase mode fixed from the enclosing declarations through
// the body and its calls, even when both modes share one dataflow solve.
type ModeMasks = [hir_def::execution_env::EnvFlags; 2];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextFlow {
    /// Bare assignment targets whose storage is private to this invocation.
    pub(crate) local_writes: FxHashSet<ExprId>,
    torn_exports: Box<[NormName]>,
    environments: Option<ModeMasks>,
    context_file: Option<FileId>,
    paired_base: Option<hir_def::ModuleId>,
    proceed_base: Option<hir_def::MethodId>,
}

#[derive(Default)]
pub(crate) struct TextCompilation {
    environments: ModeMasks,
    pub(crate) choices: FxHashMap<hir_def::LocalRange, bool>,
    pub(crate) excluded: FxHashSet<StmtId>,
    pub(crate) declared_writes: FxHashSet<ExprId>,
    base_local_names: Arc<FxHashSet<NormName>>,
    declared_local_names: FxHashSet<NormName>,
}

fn torn_method_names(db: &dyn HirDatabase, file: FileId) -> &FxHashSet<NormName> {
    hir_def::module_interface::torn_method_names_query(db, base_db::FileIdInput::new(db, file))
}

fn local_write_names(body: &Body, writes: &FxHashSet<ExprId>) -> FxHashSet<NormName> {
    writes
        .iter()
        .filter_map(|&id| match body.expr(id) {
            Expr::Path(name) => Some(NormName::intern(name.as_str())),
            _ => None,
        })
        .collect()
}

fn non_val_param_names(body: &Body) -> FxHashSet<NormName> {
    body.params()
        .filter_map(|id| {
            let binding = body.binding(id);
            (!binding.is_val).then(|| NormName::intern(binding.name.as_str()))
        })
        .collect()
}

pub(crate) fn is_non_val_param(body: &Body, name: &str) -> bool {
    let target = NormName::intern(name);
    body.params().any(|id| {
        let binding = body.binding(id);
        !binding.is_val && NormName::intern(binding.name.as_str()) == target
    })
}

fn implicit_local_names(
    body: &Body,
    locals: &FxHashMap<String, ImplicitLocalInfo>,
    non_val_params: &FxHashSet<NormName>,
) -> FxHashSet<NormName> {
    let mut names = FxHashSet::default();
    for info in locals.values() {
        names.insert(NormName::intern(info.name.as_str()));
        for assignment in &info.assignments {
            if let Expr::Path(name) = body.expr(assignment.target) {
                names.insert(NormName::intern(name.as_str()));
            }
        }
    }
    names.retain(|name| !non_val_params.contains(name));
    names
}

pub(crate) fn unscoped_local_names(
    body: &Body,
    locals: &FxHashMap<String, ImplicitLocalInfo>,
) -> FxHashSet<NormName> {
    let non_val_params = non_val_param_names(body);
    let mut names = implicit_local_names(body, locals, &non_val_params);
    names.extend(body.bindings_iter().filter_map(|(_, binding)| {
        let name = NormName::intern(binding.name.as_str());
        (!non_val_params.contains(&name)).then_some(name)
    }));
    names
}

impl TextFlow {
    pub(crate) fn torn_methods(&self, db: &dyn HirDatabase) -> FxHashSet<NormName> {
        self.context_file
            .into_iter()
            .chain(self.paired_base.map(|base| base.file_id))
            .flat_map(|file| torn_method_names(db, file).iter().copied())
            .chain(self.torn_exports.iter().copied())
            .collect()
    }

    // Decisions in separate directives are correlated by the environment.
    // Share a solve between environments that select the same paths.
    pub(crate) fn compilations(
        &self,
        body: &Body,
        owner: DefWithBodyId,
        implicit_locals: &FxHashMap<String, ImplicitLocalInfo>,
    ) -> Vec<TextCompilation> {
        if self.environments.is_some_and(|env| env.iter().all(|e| e.is_empty())) {
            return Vec::new();
        }
        let non_val_params = non_val_param_names(body);
        let mut base = local_write_names(body, &self.local_writes);
        base.extend(implicit_local_names(body, implicit_locals, &non_val_params));
        base.retain(|name| !non_val_params.contains(name));
        let base_local_names = Arc::new(base);
        if !body.stmts_iter().any(|(_, stmt)| matches!(stmt, Stmt::PreprocIf(_))) {
            return vec![TextCompilation {
                environments: self.environments.unwrap_or_default(),
                base_local_names,
                ..Default::default()
            }];
        }
        let mut result: Vec<TextCompilation> = Vec::new();
        let environments = self.environments.unwrap_or_default();
        let unknown = self.environments.is_none().then_some((0, Default::default()));
        let modes = environments
            .into_iter()
            .enumerate()
            .flat_map(|(mode, mask)| mask.iter().map(move |env| (mode, env)));
        for (mode, env) in modes.chain(unknown) {
            let mut scopes = BodyCompileScopes {
                server_mode: self.environments.map(|_| mode == 1),
                preproc_choices: Some(FxHashMap::default()),
                ..Default::default()
            };
            let (st, sf) = hir_def::execution_env::initial_server_mode_envs(env);
            collect_body_compile_scopes(
                body,
                body.body_stmts_typed(),
                PreprocBranchState {
                    definite: env,
                    possible: env,
                    server_true: st,
                    server_false: sf,
                    in_dead_branch: false,
                    in_dead_mode: false,
                },
                &mut scopes,
            );
            let choices = scopes.preproc_choices.unwrap_or_default();
            if let Some(compilation) = result.iter_mut().find(|c| c.choices == choices) {
                compilation.environments[mode] = compilation.environments[mode] | env;
                continue;
            }
            let excluded = body
                .stmts_iter()
                .filter_map(|(id, _)| (!scopes.statements.contains_key(&id)).then_some(id))
                .collect();
            // A conditional declaration owns the name only where the
            // declaration itself is guaranteed, not wherever it may occur.
            let mut declared_writes = FxHashSet::default();
            if matches!(owner, DefWithBodyId::Method(_)) && !env.is_empty() {
                for (key, bindings) in scopes.bindings {
                    if !bindings.iter().any(|&stmt| {
                        matches!(body.stmt(stmt), Stmt::VarDecl { .. })
                            && scopes
                                .statements
                                .get(&stmt)
                                .is_some_and(|scope| scope.definite.contains(env))
                    }) {
                        continue;
                    }
                    if let Some(assignments) = scopes.assignments.get(&key) {
                        for &stmt in assignments {
                            if let Stmt::Assign { target, .. } = body.stmt(stmt) {
                                declared_writes.insert(ExprId::from_idx(*target));
                            }
                        }
                    }
                }
            }
            let mut declared_local_names = local_write_names(body, &declared_writes);
            declared_local_names.retain(|name| !non_val_params.contains(name));
            let mut environments = ModeMasks::default();
            environments[mode] = env;
            result.push(TextCompilation {
                environments,
                choices,
                excluded,
                declared_writes,
                base_local_names: Arc::clone(&base_local_names),
                declared_local_names,
            });
        }
        result
    }

    pub(crate) fn unscoped_compilation(
        &self,
        body: &Body,
        implicit_locals: &FxHashMap<String, ImplicitLocalInfo>,
    ) -> TextCompilation {
        let non_val_params = non_val_param_names(body);
        let mut base = unscoped_local_names(body, implicit_locals);
        base.extend(local_write_names(body, &self.local_writes));
        base.retain(|name| !non_val_params.contains(name));
        TextCompilation { base_local_names: Arc::new(base), ..Default::default() }
    }

    // A user candidate identifies one declaration, not necessarily the one
    // compiled here. All applicable variants must attest a copy. A direct
    // call within a client cannot enter another client's implementation.
    pub(crate) fn user_passing(
        &self,
        db: &dyn HirDatabase,
        compilation: &TextCompilation,
        method: hir_def::MethodId,
        position: usize,
    ) -> crate::possible_writes::Rebinding {
        use crate::possible_writes::Rebinding;
        use hir_def::execution_env::EnvFlags;

        if db.interface_method(method).is_none()
            || torn_method_names(db, method.module.file_id).contains(&method.local_id.name)
        {
            return Rebinding::Unattested;
        }
        let local = self.context_file == Some(method.module.file_id)
            || self.paired_base == Some(method.module);
        let metadata = db.module_metadata(method.module);
        let local_remote = local
            && matches!(
                metadata.module_type,
                bsl_metadata::ModuleType::FormModule | bsl_metadata::ModuleType::CommandModule
            );
        let remote_callers = if local_remote {
            EnvFlags::ALL_CLIENTS
        } else if !local && metadata.common_module.as_ref().is_some_and(|cm| cm.is_server_call()) {
            EnvFlags::SERVER_CALL_CALLERS
        } else {
            EnvFlags::EMPTY
        };
        let mut copies = ModeMasks::default();
        let mut possible_copies = ModeMasks::default();
        let mut definite_writers = ModeMasks::default();
        let mut possible_writers = ModeMasks::default();
        let mut missing_variants = ModeMasks::default();
        // Namesakes have contiguous ordinals. Reading those keys through the
        // first miss also observes a newly added variant without depending
        // on the whole interface of the target module.
        for ordinal in 0.. {
            let mut id = method;
            id.local_id.ordinal = ordinal;
            let Some(variant) = db.interface_method(id) else { break };
            if variant.preproc_contradiction {
                continue;
            }
            let possible = variant.preproc_env | variant.preproc_undecided;
            let target = if local && !local_remote {
                possible
            } else {
                crate::method_environment::possible_declaration_env(
                    db,
                    method.module.file_id,
                    &metadata,
                    Some(&variant),
                    &db.env_options_for_file(method.module.file_id),
                )
                .unwrap_or(possible)
            };
            for mode in 0..2 {
                match variant.params.get(position) {
                    Some(param) if param.is_val => {
                        copies[mode] =
                            copies[mode] | (variant.preproc_modes.definite[mode] & target);
                        possible_copies[mode] =
                            possible_copies[mode] | (variant.preproc_modes.possible[mode] & target);
                    }
                    Some(_) => {
                        definite_writers[mode] = definite_writers[mode]
                            | (variant.preproc_modes.definite[mode] & target);
                        possible_writers[mode] = possible_writers[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                    }
                    None => {
                        missing_variants[mode] = missing_variants[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                        possible_writers[mode] = possible_writers[mode]
                            | (variant.preproc_modes.possible[mode] & target);
                    }
                }
            }
        }
        if self.environments.is_none() {
            let writes = definite_writers.iter().any(|env| !env.is_empty());
            let copies_possible = possible_copies.iter().any(|env| !env.is_empty());
            let has_missing = missing_variants.iter().any(|env| !env.is_empty());
            if writes && !copies_possible && !has_missing && copies.iter().all(|env| env.is_empty())
            {
                return Rebinding::Certain;
            }
            return if possible_writers.iter().all(|env| env.is_empty())
                && copies.iter().any(|env| !env.is_empty())
            {
                Rebinding::Cannot
            } else {
                Rebinding::Unattested
            };
        }
        let mut certain = true;
        let mut saw_caller = false;
        for (mode, caller) in compilation.environments.into_iter().enumerate() {
            if caller.is_empty() {
                continue;
            }
            saw_caller = true;
            if caller.intersects(possible_copies[mode]) || caller.intersects(missing_variants[mode])
            {
                certain = false;
                continue;
            }
            let missing = caller.without(definite_writers[mode]);
            if missing.is_empty() {
                continue;
            }
            if !remote_callers.contains(missing)
                || !definite_writers[mode].contains(EnvFlags::SERVER)
                || possible_copies[mode].intersects(EnvFlags::SERVER)
                || missing_variants[mode].intersects(EnvFlags::SERVER)
            {
                certain = false;
            }
        }
        if saw_caller && certain {
            return Rebinding::Certain;
        }
        // A caller lacking a local implementation may reach the server,
        // never an unrelated client or external connection implementation.
        for (mode, caller) in compilation.environments.into_iter().enumerate() {
            if caller.intersects(possible_writers[mode]) {
                return Rebinding::Unattested;
            }
            let missing = caller.without(copies[mode]);
            if missing.is_empty() {
                continue;
            }
            if !remote_callers.contains(missing)
                || !copies[mode].contains(EnvFlags::SERVER)
                || possible_writers[mode].intersects(EnvFlags::SERVER)
            {
                return Rebinding::Unattested;
            }
        }
        Rebinding::Cannot
    }

    pub(crate) fn proceed_passing(
        &self,
        db: &dyn HirDatabase,
        compilation: &TextCompilation,
        name: &Name,
        position: usize,
    ) -> Option<crate::possible_writes::Rebinding> {
        is_proceed_with_call_name(name).then(|| {
            self.proceed_base.map_or(crate::possible_writes::Rebinding::Unattested, |method| {
                self.user_passing(db, compilation, method, position)
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyInferenceResult {
    pub owner: DefWithBodyId,
    text_flow: TextFlow,
    pub var_types: FxHashMap<String, TypeId>,
    pub implicit_locals: FxHashMap<String, ImplicitLocalInfo>,
    pub binding_types: FxHashMap<BindingId, TypeId>,
    pub expr_types: FxHashMap<ExprId, TypeId>,
    pub(crate) notify_constructor_environments: FxHashMap<ExprId, NotifyConstructorEnvironment>,
    /// Bare-path read answers keyed by `ExprId`, so later consumers can project the same
    /// inference result onto any selected notification receiver.
    pub(crate) notify_receiver_resolutions: FxHashMap<ExprId, (BareNameOrigin, TypeId)>,
    /// Bare reads keyed by `ExprId` that stopped on an incomplete surface; the same
    /// consumers must not read such a receiver as proven foreign.
    pub(crate) notify_receiver_indeterminate: FxHashSet<ExprId>,
    pub assignment_target_resolutions: FxHashMap<ExprId, BareNameResolution>,
    pub(crate) rejected_assignment_targets: FxHashSet<ExprId>,
    pub diagnostics: Vec<InferenceDiagnostic>,
    pub call_arg_bindings: Vec<CallArgBinding>,
    /// Statements walked inside a `#Если` branch nothing proves compiled (see
    /// `InferenceContext::in_uncompiled_branch`): the syntax-level checks that
    /// must stay silent there read it.
    pub uncompiled_stmts: Vec<StmtId>,
    /// Statements walked inside a `#Если` branch, or a method under a module-level
    /// one, that every environment of a known body decidably skips (see
    /// `InferenceContext::in_dead_branch`): the argument checks of syntax-level
    /// call diagnostics read it.
    pub dead_stmts: Vec<StmtId>,
    /// The module-level `#Если` around the whole method leaves no environment of a known
    /// body. A body without statements has no [`Self::dead_stmts`] to tell it.
    pub owner_is_dead: bool,
    pub query_facts: crate::query_in_loop::BodyQueryFacts,
    /// True when query facts were deferred instead of solved; the empty facts above
    /// are then unknown, not a complete answer.
    pub query_facts_incomplete: bool,
    /// True when inference needed reaching definitions it was forbidden to solve;
    /// consumers must treat its dependent facts as unknown, not as a proved absence.
    pub reaching_defs_incomplete: bool,
    /// Work the deferred reaching-definitions solve actually used.
    pub reaching_defs_work_spent: usize,

    pub(crate) return_expr_ids: Vec<ExprId>,
    /// Some value the method returns may have no known type. The return type cannot say so: an
    /// unknown arm is absorbed by the concrete arms of the union, so the result typed as one
    /// reference may still hold whatever that arm produced.
    pub(crate) open_result: bool,
}

impl BodyInferenceResult {
    pub fn empty_for(owner: DefWithBodyId) -> Self {
        Self {
            owner,
            text_flow: TextFlow::default(),
            var_types: FxHashMap::default(),
            implicit_locals: FxHashMap::default(),
            binding_types: FxHashMap::default(),
            expr_types: FxHashMap::default(),
            notify_constructor_environments: FxHashMap::default(),
            notify_receiver_resolutions: FxHashMap::default(),
            notify_receiver_indeterminate: FxHashSet::default(),
            assignment_target_resolutions: FxHashMap::default(),
            rejected_assignment_targets: FxHashSet::default(),
            diagnostics: Vec::new(),
            call_arg_bindings: Vec::new(),
            uncompiled_stmts: Vec::new(),
            dead_stmts: Vec::new(),
            owner_is_dead: false,
            query_facts: Default::default(),
            query_facts_incomplete: false,
            reaching_defs_incomplete: false,
            reaching_defs_work_spent: 0,
            return_expr_ids: Vec::new(),
            open_result: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCodeInferenceResult {
    pub owner: DefWithBodyId,
    text_flow: TextFlow,
    pub var_types: FxHashMap<String, TypeId>,
    pub implicit_locals: FxHashMap<String, ImplicitLocalInfo>,
    pub binding_types: FxHashMap<BindingId, TypeId>,
    pub expr_types: FxHashMap<ExprId, TypeId>,
    pub(crate) notify_constructor_environments: FxHashMap<ExprId, NotifyConstructorEnvironment>,
    /// Bare-path read answers keyed by `ExprId`, shared with the method-body projection.
    pub(crate) notify_receiver_resolutions: FxHashMap<ExprId, (BareNameOrigin, TypeId)>,
    /// See [`BodyInferenceResult::notify_receiver_indeterminate`].
    pub(crate) notify_receiver_indeterminate: FxHashSet<ExprId>,
    pub assignment_target_resolutions: FxHashMap<ExprId, BareNameResolution>,
    pub(crate) rejected_assignment_targets: FxHashSet<ExprId>,
    pub diagnostics: Vec<InferenceDiagnostic>,
    pub call_arg_bindings: Vec<CallArgBinding>,
    /// See [`BodyInferenceResult::uncompiled_stmts`].
    pub uncompiled_stmts: Vec<StmtId>,
    /// See [`BodyInferenceResult::dead_stmts`].
    pub dead_stmts: Vec<StmtId>,
    pub query_facts: crate::query_in_loop::BodyQueryFacts,
    /// See [`BodyInferenceResult::query_facts_incomplete`].
    pub query_facts_incomplete: bool,
    /// See [`BodyInferenceResult::reaching_defs_incomplete`].
    pub reaching_defs_incomplete: bool,
    /// See [`BodyInferenceResult::reaching_defs_work_spent`].
    pub reaching_defs_work_spent: usize,
}

impl Default for ModuleCodeInferenceResult {
    fn default() -> Self {
        Self {
            owner: DefWithBodyId::ModuleCode,
            text_flow: TextFlow::default(),
            var_types: FxHashMap::default(),
            implicit_locals: FxHashMap::default(),
            binding_types: FxHashMap::default(),
            expr_types: FxHashMap::default(),
            notify_constructor_environments: FxHashMap::default(),
            notify_receiver_resolutions: FxHashMap::default(),
            notify_receiver_indeterminate: FxHashSet::default(),
            assignment_target_resolutions: FxHashMap::default(),
            rejected_assignment_targets: FxHashSet::default(),
            diagnostics: Vec::new(),
            call_arg_bindings: Vec::new(),
            uncompiled_stmts: Vec::new(),
            dead_stmts: Vec::new(),
            query_facts: Default::default(),
            query_facts_incomplete: false,
            reaching_defs_incomplete: false,
            reaching_defs_work_spent: 0,
        }
    }
}

impl ModuleCodeInferenceResult {
    pub fn from_body(body: BodyInferenceResult) -> Self {
        debug_assert!(
            matches!(body.owner, DefWithBodyId::ModuleCode),
            "ModuleCodeInferenceResult::from_body requires DefWithBodyId::ModuleCode owner"
        );
        Self {
            owner: body.owner,
            text_flow: body.text_flow,
            var_types: body.var_types,
            implicit_locals: body.implicit_locals,
            binding_types: body.binding_types,
            expr_types: body.expr_types,
            notify_constructor_environments: body.notify_constructor_environments,
            notify_receiver_resolutions: body.notify_receiver_resolutions,
            notify_receiver_indeterminate: body.notify_receiver_indeterminate,
            assignment_target_resolutions: body.assignment_target_resolutions,
            rejected_assignment_targets: body.rejected_assignment_targets,
            diagnostics: body.diagnostics,
            call_arg_bindings: body.call_arg_bindings,
            uncompiled_stmts: body.uncompiled_stmts,
            dead_stmts: body.dead_stmts,
            query_facts: body.query_facts,
            query_facts_incomplete: body.query_facts_incomplete,
            reaching_defs_incomplete: body.reaching_defs_incomplete,
            reaching_defs_work_spent: body.reaching_defs_work_spent,
        }
    }
}

#[derive(Debug, Clone)]
pub enum InferOwnerResult {
    Method(Arc<BodyInferenceResult>),
    ModuleCode(Arc<ModuleCodeInferenceResult>),
}

impl InferOwnerResult {
    pub(crate) fn text_flow(&self) -> &TextFlow {
        match self {
            Self::Method(r) => &r.text_flow,
            Self::ModuleCode(r) => &r.text_flow,
        }
    }

    pub fn owner(&self) -> DefWithBodyId {
        match self {
            InferOwnerResult::Method(r) => r.owner,
            InferOwnerResult::ModuleCode(r) => r.owner,
        }
    }

    pub fn type_id_of_expr(&self, expr: ExprId) -> Option<TypeId> {
        match self {
            InferOwnerResult::Method(r) => r.expr_types.get(&expr).copied(),
            InferOwnerResult::ModuleCode(r) => r.expr_types.get(&expr).copied(),
        }
    }

    pub fn assignment_target_resolution(&self, expr: ExprId) -> Option<&BareNameResolution> {
        match self {
            InferOwnerResult::Method(r) => r.assignment_target_resolutions.get(&expr),
            InferOwnerResult::ModuleCode(r) => r.assignment_target_resolutions.get(&expr),
        }
    }

    pub(crate) fn assignment_target_resolutions(&self) -> &FxHashMap<ExprId, BareNameResolution> {
        match self {
            InferOwnerResult::Method(r) => &r.assignment_target_resolutions,
            InferOwnerResult::ModuleCode(r) => &r.assignment_target_resolutions,
        }
    }

    pub(crate) fn rejected_assignment_targets(&self) -> &FxHashSet<ExprId> {
        match self {
            InferOwnerResult::Method(r) => &r.rejected_assignment_targets,
            InferOwnerResult::ModuleCode(r) => &r.rejected_assignment_targets,
        }
    }

    /// Semantic origin of a bare-name value read, when the cascade resolved it.
    pub fn bare_name_read_origin(&self, expr: ExprId) -> Option<BareNameOrigin> {
        self.notify_receiver_resolution(expr).map(|(origin, _)| origin)
    }

    /// Whether a bare-name value read stopped on an incomplete surface instead of resolving
    /// or proving absence.
    pub fn bare_name_read_is_indeterminate(&self, expr: ExprId) -> bool {
        self.notify_receiver_is_indeterminate(expr)
    }

    pub(crate) fn notify_receiver_resolution(
        &self,
        expr: ExprId,
    ) -> Option<(BareNameOrigin, TypeId)> {
        match self {
            InferOwnerResult::Method(r) => r.notify_receiver_resolutions.get(&expr).copied(),
            InferOwnerResult::ModuleCode(r) => r.notify_receiver_resolutions.get(&expr).copied(),
        }
    }

    /// `true` when the bare read stopped on an incomplete surface instead of being
    /// absent: a consumer must not read it as a proven non-local value.
    pub(crate) fn notify_receiver_is_indeterminate(&self, expr: ExprId) -> bool {
        match self {
            InferOwnerResult::Method(r) => r.notify_receiver_indeterminate.contains(&expr),
            InferOwnerResult::ModuleCode(r) => r.notify_receiver_indeterminate.contains(&expr),
        }
    }

    pub(crate) fn notify_constructor_environment(
        &self,
        expr: ExprId,
    ) -> Option<NotifyConstructorEnvironment> {
        match self {
            InferOwnerResult::Method(r) => r.notify_constructor_environments.get(&expr).copied(),
            InferOwnerResult::ModuleCode(r) => {
                r.notify_constructor_environments.get(&expr).copied()
            }
        }
    }

    pub(crate) fn notify_constructor_registration_envs(
        &self,
        expr: ExprId,
    ) -> Option<(hir_def::execution_env::EnvFlags, hir_def::execution_env::EnvFlags)> {
        self.notify_constructor_environment(expr)
            .map(NotifyConstructorEnvironment::registration_envs)
    }

    pub fn expr_types(&self) -> &FxHashMap<ExprId, TypeId> {
        match self {
            InferOwnerResult::Method(r) => &r.expr_types,
            InferOwnerResult::ModuleCode(r) => &r.expr_types,
        }
    }

    pub fn type_id_of_binding(&self, binding: BindingId) -> Option<TypeId> {
        match self {
            InferOwnerResult::Method(r) => r.binding_types.get(&binding).copied(),
            InferOwnerResult::ModuleCode(r) => r.binding_types.get(&binding).copied(),
        }
    }

    pub fn var_types(&self) -> &FxHashMap<String, TypeId> {
        match self {
            InferOwnerResult::Method(r) => &r.var_types,
            InferOwnerResult::ModuleCode(r) => &r.var_types,
        }
    }

    pub fn implicit_locals(&self) -> &FxHashMap<String, ImplicitLocalInfo> {
        match self {
            InferOwnerResult::Method(r) => &r.implicit_locals,
            InferOwnerResult::ModuleCode(r) => &r.implicit_locals,
        }
    }

    /// Whether `name` is a local this body owns in `compilation`, by inference's own
    /// criterion: an implicit local admitted by `assignment_can_declare_implicit_local`,
    /// or a write inference attributed to a local of this body.
    pub(crate) fn owns_local_name(&self, compilation: &TextCompilation, name: &str) -> bool {
        let target = NormName::intern(name);
        compilation.base_local_names.contains(&target)
            || compilation.declared_local_names.contains(&target)
    }

    pub fn binding_types(&self) -> &FxHashMap<BindingId, TypeId> {
        match self {
            InferOwnerResult::Method(r) => &r.binding_types,
            InferOwnerResult::ModuleCode(r) => &r.binding_types,
        }
    }

    pub fn diagnostics(&self) -> &[InferenceDiagnostic] {
        match self {
            InferOwnerResult::Method(r) => &r.diagnostics,
            InferOwnerResult::ModuleCode(r) => &r.diagnostics,
        }
    }

    pub fn call_arg_bindings(&self) -> &[CallArgBinding] {
        match self {
            InferOwnerResult::Method(r) => &r.call_arg_bindings,
            InferOwnerResult::ModuleCode(r) => &r.call_arg_bindings,
        }
    }

    /// Callee ranges in this body whose call resolved to a user method, paired with that
    /// method's declaring module.
    pub fn user_call_modules(
        &self,
        source_map: &hir_def::BodySourceMap,
    ) -> FxHashMap<hir_def::LocalRange, hir_def::ModuleId> {
        let mut out = FxHashMap::default();
        for binding in self.call_arg_bindings() {
            let Some(range) = source_map.expr_range(binding.call_expr) else {
                continue;
            };
            if let Some(module) =
                binding.candidate.candidates.as_slice().iter().find_map(|sig| match sig.id {
                    crate::call_resolution::CandidateId::User { method, .. } => {
                        Some(hir_def::MethodId::from(method).module)
                    }
                    _ => None,
                })
            {
                out.insert(range, module);
            }
        }
        out
    }

    pub fn uncompiled_stmts(&self) -> &[StmtId] {
        match self {
            InferOwnerResult::Method(r) => &r.uncompiled_stmts,
            InferOwnerResult::ModuleCode(r) => &r.uncompiled_stmts,
        }
    }

    pub fn dead_stmts(&self) -> &[StmtId] {
        match self {
            InferOwnerResult::Method(r) => &r.dead_stmts,
            InferOwnerResult::ModuleCode(r) => &r.dead_stmts,
        }
    }

    /// See [`BodyInferenceResult::owner_is_dead`]. Module code is never under a region as a whole.
    pub fn owner_is_dead(&self) -> bool {
        match self {
            InferOwnerResult::Method(r) => r.owner_is_dead,
            InferOwnerResult::ModuleCode(_) => false,
        }
    }

    /// Whether query facts were deferred. Consumers must not read the empty
    /// [`BodyQueryFacts`] as complete when this is true.
    pub fn query_facts_incomplete(&self) -> bool {
        match self {
            InferOwnerResult::Method(r) => r.query_facts_incomplete,
            InferOwnerResult::ModuleCode(r) => r.query_facts_incomplete,
        }
    }

    /// Whether inference needed reaching definitions it was forbidden to solve.
    pub fn reaching_defs_incomplete(&self) -> bool {
        match self {
            InferOwnerResult::Method(r) => r.reaching_defs_incomplete,
            InferOwnerResult::ModuleCode(r) => r.reaching_defs_incomplete,
        }
    }

    /// Work the deferred reaching-definitions solve actually used.
    pub fn reaching_defs_work_spent(&self) -> usize {
        match self {
            InferOwnerResult::Method(r) => r.reaching_defs_work_spent,
            InferOwnerResult::ModuleCode(r) => r.reaching_defs_work_spent,
        }
    }
}

pub fn infer_owner(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> InferOwnerResult {
    match owner {
        DefWithBodyId::Method(local_id) => {
            let module_id = hir_def::ModuleId { file_id };
            let method_id = hir_def::MethodId { module: module_id, local_id };
            let method_input = MethodIdInput::new(db, method_id);
            InferOwnerResult::Method(db.infer_method(method_input))
        }
        DefWithBodyId::ModuleCode => InferOwnerResult::ModuleCode(db.infer_module_code(file_id)),
    }
}

/// The ordinary body inference a notification projection needs. Query facts are
/// deferred because this projection does not consume them; reaching-definitions
/// reads run only when their complete solve fits the projection's shared budget.
/// When every constructor candidate in `owner` is static with unshadowed bare
/// receivers, [`InferenceContext::try_infer_notify_candidates_fast`] resolves
/// those candidates directly without inferring unrelated statements or triggering
/// cross-module callee inference.
pub(crate) fn infer_owner_for_notify(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    candidate_exprs: &[ExprId],
    work_limit: usize,
) -> InferOwnerResult {
    let mut ctx = match owner {
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
            let input = MethodIdInput::new(db, method);
            InferenceContext::new_for_method(db, input, db.method_body_ref(input))
        }
        DefWithBodyId::ModuleCode => {
            let lower =
                hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
            if lower.body.expr_count() == body.expr_count()
                && lower.body.stmt_count() == body.stmt_count()
            {
                InferenceContext::new_for_module_code(db, file_id, &lower.body)
            } else {
                InferenceContext::new_for_module_code(db, file_id, &Arc::new(body.clone()))
            }
        }
    };
    ctx.defer_query_facts();
    ctx.defer_reaching_definitions_with_limit(work_limit);
    if !ctx.try_infer_notify_candidates_fast(candidate_exprs) {
        ctx.infer_all_without_definite_init();
    }
    finish_owner_inference(owner, ctx.finish())
}

/// How often a deferred reaching-definitions solve checks for cancellation.
const DEFERRED_REACHING_DEFS_CANCEL_INTERVAL: usize = 128;

/// Charges one deferred-solve payment. A payment larger than the remaining
/// allowance is refused without spending anything; accepted work reaches the
/// cancellation check as soon as the interval is crossed, including a large
/// prepayment for an index or suffix-table allocation.
fn charge_deferred_reaching_defs(
    remaining: &Cell<usize>,
    spent: &Cell<usize>,
    since_cancel: &Cell<usize>,
    work: usize,
    cancel: &mut dyn FnMut(),
) -> bool {
    let available = remaining.get();
    if work > available {
        return false;
    }
    remaining.set(available - work);
    spent.set(spent.get().saturating_add(work));
    let since = since_cancel.get().saturating_add(work);
    since_cancel.set(since % DEFERRED_REACHING_DEFS_CANCEL_INTERVAL);
    if since >= DEFERRED_REACHING_DEFS_CANCEL_INTERVAL {
        cancel();
    }
    true
}

/// Callee identities whose bare calls resolve to the platform's global callable surface.
/// Variables keep BSL's separate value namespace; callable shadows and unread global
/// surfaces prevent a proof. The optional routes select the same bodies as inference.
pub fn unshadowed_platform_global_calls<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> FxHashSet<ExprId> {
    routed_inference_context(db, file_id, owner, effective, weaving)
        .map(|mut context| context.proven_platform_global_calls())
        .unwrap_or_default()
}

/// The names among `names` that a declaration of the module, of the global context, or of the
/// implicit receiver (such as an ordinary form's main-attribute object) takes over from the
/// platform, or cannot be proven platform-owned due to unread surfaces. Reads only the owner's
/// own body so per-method Salsa queries keep their isolation.
pub(crate) fn shadowed_call_names(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    names: &[Name],
) -> Vec<Name> {
    let mut context = match owner {
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
            if db.interface_method(method).is_none() {
                return Vec::new();
            }
            let input = MethodIdInput::new(db, method);
            InferenceContext::new_for_method(db, input, db.method_body_ref(input))
        }
        DefWithBodyId::ModuleCode => {
            let lower =
                hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
            InferenceContext::new_for_module_code(db, file_id, &lower.body)
        }
    };
    names.iter().filter(|name| context.is_guard_call_shadowed(name)).cloned().collect()
}

/// Visible module-level and application-module exported `Перем` variables referenced in a body.
#[derive(Default, Clone)]
pub(crate) struct SharedModuleVars {
    /// Canonical folded (`NormName::as_str`) names referenced in `body` for both current-module
    /// `Перем` and application-module exported `Перем` (invalidated by any mutating call or
    /// `Выполнить`).
    pub(crate) call_mutable: FxHashSet<Name>,
    /// Current-module `Перем` declarations referenced in `body` (also invalidated by self-object
    /// field writes).
    pub(crate) own_by_norm: FxHashSet<NormName>,
}

type PreprocDecisionKey = (cfg_types::LocalRange, Option<cfg_types::LocalRange>);

fn collect_local_bindings_stmts(
    body: &Body,
    stmts: &[StmtIdx],
    dead_stmts: &FxHashSet<StmtIdx>,
    decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
    out: &mut FxHashSet<NormName>,
) {
    for &stmt_idx in stmts {
        if dead_stmts.contains(&stmt_idx) {
            continue;
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::VarDecl { bindings } => {
                for &b in bindings.iter() {
                    out.insert(NormName::intern(body.binding_idx(b).name.as_str()));
                }
            }
            Stmt::For { var, body: inner, .. } | Stmt::ForEach { var, body: inner, .. } => {
                out.insert(NormName::intern(body.binding_idx(*var).name.as_str()));
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
            }
            Stmt::While { body: inner, .. } => {
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
            }
            Stmt::If(if_stmt) => {
                collect_local_bindings_stmts(
                    body,
                    &if_stmt.then_branch,
                    dead_stmts,
                    decisions,
                    out,
                );
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                }
            }
            Stmt::Try { body: inner, except } => {
                collect_local_bindings_stmts(body, inner, dead_stmts, decisions, out);
                collect_local_bindings_stmts(body, except, dead_stmts, decisions, out);
            }
            Stmt::PreprocIf(pre) => {
                let Some(map) = decisions else {
                    continue;
                };
                let then_key = (pre.condition_range, Some(pre.directive_range));
                let then_val = map.get(&then_key).copied().flatten();
                if then_val == Some(true) {
                    collect_local_bindings_stmts(
                        body,
                        &pre.then_branch,
                        dead_stmts,
                        decisions,
                        out,
                    );
                    continue;
                }
                let mut all_prior_false = then_val == Some(false);
                let mut taken = false;
                for (cond_range, dir_range, branch) in pre.elsif_branches.iter() {
                    let key = (*cond_range, Some(*dir_range));
                    let val = map.get(&key).copied().flatten();
                    if all_prior_false && val == Some(true) {
                        collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                        taken = true;
                        break;
                    }
                    all_prior_false &= val == Some(false);
                }
                if !taken && all_prior_false {
                    if let Some(branch) = &pre.else_branch {
                        collect_local_bindings_stmts(body, branch, dead_stmts, decisions, out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Local bindings (parameters, `Перем`, loop variables) that are guaranteed active in `body` under
/// `decisions` (or unconditionally across all compilation environments when `decisions` is `None`).
pub(crate) fn active_local_bindings_for_preproc(
    body: &Body,
    dead_stmts: &FxHashSet<StmtIdx>,
    decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
) -> FxHashSet<NormName> {
    let mut locals: FxHashSet<NormName> =
        body.params().map(|id| NormName::intern(body.binding(id).name.as_str())).collect();
    collect_local_bindings_stmts(body, body.body_stmts_typed(), dead_stmts, decisions, &mut locals);
    locals
}

/// Possible execution environments of `owner` in `file_id`, along with the environments
/// compatible with `Сервер = true` and `Сервер = false` respectively (constrained by any
/// module-level `#Если` enclosing `owner`).
pub fn owner_possible_env_modes(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> (
    Option<hir_def::execution_env::EnvFlags>,
    hir_def::execution_env::EnvFlags,
    hir_def::execution_env::EnvFlags,
) {
    use hir_def::execution_env::{initial_server_mode_envs, EnvFlags};

    let possible = owner_possible_env(db, file_id, owner);
    let base = possible.unwrap_or(EnvFlags::ALL);
    let (mut st, mut sf) = initial_server_mode_envs(base);
    if let DefWithBodyId::Method(local_id) = owner {
        let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
        if let Some(decl) = db.interface_method(method) {
            st = st & decl.preproc_server_true;
            sf = sf & decl.preproc_server_false;
        }
    }
    (possible, st, sf)
}

/// Possible execution environments of `owner` in `file_id`, or `None` when the module's
/// environment is unknown (such as a standalone file without configuration metadata).
pub(crate) fn owner_possible_env(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> Option<hir_def::execution_env::EnvFlags> {
    let opts = db.env_options_for_file(file_id);
    match owner {
        DefWithBodyId::Method(local_id) => crate::method_environment::possible_method_env(
            db,
            hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id },
            &opts,
        ),
        DefWithBodyId::ModuleCode => {
            let metadata = db.module_metadata(hir_def::ModuleId { file_id });
            crate::method_environment::possible_declaration_env(db, file_id, &metadata, None, &opts)
        }
    }
}

/// Canonical folded (`NormName::as_str`) names of module-level `Перем` declarations and
/// application-module exported variables actually referenced in `body` and not unconditionally
/// shadowed by a parameter or a local binding outside `#Если` branches. Reads
/// `module_variable_names_query` and application-module interfaces so per-method Salsa queries
/// do not take a whole-file `item_tree` or `module_bodies` dependency.
pub(crate) fn module_variable_names(
    db: &dyn HirDatabase,
    file_id: FileId,
    body: &Body,
    dead_stmts: &FxHashSet<StmtIdx>,
) -> SharedModuleVars {
    let unconditional_locals = active_local_bindings_for_preproc(body, dead_stmts, None);
    let mut referenced: FxHashSet<NormName> = FxHashSet::default();
    for (_, expr) in body.exprs_iter() {
        if let Expr::Path(name) = expr {
            referenced.insert(NormName::intern(name.as_str()));
        }
    }
    if referenced.is_empty() {
        return SharedModuleVars::default();
    }
    let mut out = SharedModuleVars::default();
    let declared = hir_def::module_variable_names_query(db, base_db::FileIdInput::new(db, file_id));
    for var_name in declared.iter() {
        if !unconditional_locals.contains(var_name) && referenced.contains(var_name) {
            out.call_mutable.insert(Name::new(var_name.as_str()));
            out.own_by_norm.insert(*var_name);
        }
    }
    let resolver = hir_def::resolver::Resolver::for_module(hir_def::ModuleId::new(file_id));
    let app_exports = resolver.application_module_exports(db);
    for entry in app_exports.entries {
        if entry.capabilities.readable_as_value == Some(true)
            && matches!(entry.definition, hir_def::resolver::GlobalExportDefinition::Variable(_))
        {
            let norm = NormName::intern(entry.name.as_str());
            if !unconditional_locals.contains(&norm) && referenced.contains(&norm) {
                out.call_mutable.insert(Name::new(norm.as_str()));
            }
        }
    }
    out
}

/// Target of a member write (`base.Field = ...` or `base["Field"] = ...`) that can overwrite
/// an export module-level `Перем` when `base` may alias the current module object.
pub(crate) enum SelfWriteTarget {
    Name(NormName),
    AnyDynamic,
}

pub(crate) fn classify_self_write_target(
    body: &Body,
    target: ExprIdx,
) -> Option<(ExprIdx, SelfWriteTarget)> {
    match body.expr_idx(target) {
        Expr::Field { base, field } => {
            Some((*base, SelfWriteTarget::Name(NormName::intern(field.as_str()))))
        }
        Expr::Index { base, index } => match body.expr_idx(*index) {
            Expr::Literal(hir_def::hir::Literal::String(key)) => {
                Some((*base, SelfWriteTarget::Name(NormName::intern(key.as_str()))))
            }
            Expr::Literal(_) => None,
            _ => Some((*base, SelfWriteTarget::AnyDynamic)),
        },
        _ => None,
    }
}

pub(crate) fn type_may_be_module_self(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    match db.lookup_type(ty) {
        TypeKind::Unknown
        | TypeKind::Any
        | TypeKind::ThisObject { .. }
        | TypeKind::ThisManager { .. }
        | TypeKind::MetadataRef(_)
        | TypeKind::MetadataObject(_)
        | TypeKind::ObjectManager(_)
        | TypeKind::MetadataReference { .. } => true,
        TypeKind::PlatformObject(facet) => {
            crate::platform_type_name::is_module_backed_platform_object_name(&facet.name)
        }
        TypeKind::Union(arms) => arms.iter().any(|&arm| type_may_be_module_self(db, arm)),
        _ => false,
    }
}

/// Value flow through calls whose platform signature and receiver type are proved for this body.
pub fn platform_call_effects<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> FxHashMap<ExprId, CallEffect> {
    let _span = tracing::debug_span!("platform_call_effects").entered();
    let Some(mut context) = routed_inference_context(db, file_id, owner, effective, weaving) else {
        return FxHashMap::default();
    };
    let platform = bsl_platform::PlatformData::instance();
    let may_have_effect = |target| {
        platform.call_value_effects(target).iter().any(|effect| !effect.is_text_operation())
    };
    if context.body.is_lowering_incomplete()
        || !context.body.exprs_iter().any(|(_, expr)| match expr {
            Expr::Call { callee, .. } => match context.body.expr_idx(*callee) {
                Expr::Path(name) => {
                    platform.get_global_function(name.as_str()).is_some_and(|function| {
                        may_have_effect(CallValueEffectTarget::GlobalFunction(function.id))
                    })
                }
                Expr::Field { .. } => true,
                _ => false,
            },
            Expr::MethodCall { .. } => true,
            Expr::New { type_name: Some(name), .. } => {
                platform.get_constructors(name.as_str()).iter().any(|constructor| {
                    may_have_effect(CallValueEffectTarget::Constructor(constructor.id))
                })
            }
            _ => false,
        })
    {
        return FxHashMap::default();
    }
    let routed = effective
        .map(|route| infer_effective(db, route))
        .or_else(|| weaving.map(|route| infer_weaving(db, route)));
    if let Some(result) =
        routed.as_ref().filter(|result| result.expr_types_by_body.contains_key(&owner))
    {
        context.expr_types = result.expr_types_by_body[&owner].clone();
        context.call_arg_bindings = result
            .call_arg_bindings
            .iter()
            .filter(|binding| binding.owner == owner)
            .cloned()
            .collect();
    } else {
        // Effective inference elides copied bodies, which are inferred in the base context.
        let physical_file = effective.map_or(file_id, |route| route.base_file(db));
        let inferred = infer_owner(db, physical_file, owner);
        context.expr_types = inferred.expr_types().clone();
        context.call_arg_bindings = inferred.call_arg_bindings().to_vec();
    }
    context.proven_call_effects()
}

fn routed_inference_context<'db>(
    db: &'db dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    effective: Option<EffectiveModuleId<'db>>,
    weaving: Option<hir_def::weaving::WeavingModuleId<'db>>,
) -> Option<InferenceContext<'db>> {
    if effective.is_some_and(|route| route.ext_file(db) != file_id)
        || weaving.is_some_and(|route| route.ext_file(db) != file_id)
    {
        return None;
    }
    // A physical method's proofs must not depend on other bodies or their offsets.
    // Weaving changes the resolver but keeps the physical lowering.
    let body = if let Some(eid) = effective {
        let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
        match owner {
            DefWithBodyId::Method(key) => Arc::clone(&bodies.lower_result(key)?.result.body),
            DefWithBodyId::ModuleCode => Arc::clone(bodies.module_code_arc()?),
        }
    } else {
        match owner {
            DefWithBodyId::Method(local_id) => {
                let method = hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id };
                Arc::clone(&db.method_lower(MethodIdInput::new(db, method))?.body)
            }
            DefWithBodyId::ModuleCode => {
                let lower =
                    hir_def::queries::module_code_lower_query(db, FileIdInput::new(db, file_id));
                Arc::clone(&lower.body)
            }
        }
    };
    let context = if let Some(eid) = effective {
        let changed = matches!(owner, DefWithBodyId::Method(key)
            if hir_def::effective_module::changed_method_keys(db, eid).contains(&key));
        InferenceContext::new_effective(
            db,
            eid.base_file(db),
            changed.then_some(eid.ext_file(db)),
            hir_def::effective_module::module_interface_effective(db, eid),
            owner,
            &body,
        )
    } else if let Some(wid) = weaving {
        InferenceContext::new_weaving(
            db,
            file_id,
            hir_def::ModuleId::new(wid.base_file(db)),
            owner,
            &body,
        )
    } else {
        InferenceContext::new_impl(
            db,
            file_id,
            owner,
            InferenceContext::own_flow(owner, &body),
            false,
        )
    };
    Some(context)
}

fn platform_global_is_callable(name: &Name) -> bool {
    builtin::builtin_functions().get(name.as_str()).is_some()
        || bsl_platform::PlatformGlobalCatalog::instance().lookup(name.as_str()).is_some_and(
            |symbol| {
                symbol.kind == bsl_platform::PlatformGlobalKind::Function
                    && symbol.capabilities.callable == Some(true)
            },
        )
}

pub(crate) fn selected_signature(binding: &CandidateCallBinding) -> Option<&CallSignature> {
    let candidate = binding.resolution.selection.sole_candidate()?;
    binding.candidates.as_slice().iter().find(|signature| signature.id == candidate)
}

fn proven_signature_effect(
    target: CallValueEffectTarget,
    signature: &CallSignature,
    argument_count: usize,
) -> Option<CallEffect> {
    let expected = match target {
        CallValueEffectTarget::GlobalFunction(id) => CandidateId::Builtin {
            callable: BuiltinCallableId::PlatformGlobal(id),
            signature_ordinal: 0,
        },
        CallValueEffectTarget::Method(id) | CallValueEffectTarget::Constructor(id) => {
            CandidateId::Platform { method_id: id, signature: PlatformSignatureSlot::Base }
        }
    };
    let transfers = bsl_platform::PlatformData::instance().call_value_effects(target);
    if signature.id != expected || !transfers.iter().any(|effect| !effect.is_text_operation()) {
        return None;
    }
    let is_constructor = matches!(target, CallValueEffectTarget::Constructor(_));
    let no_writeback = transfers.contains(&CallValueEffect::NoArgumentWriteback {
        parameter_count: signature.params.len(),
    });
    let mut effect = CallEffect::default();
    for (position, param) in signature.params.iter().enumerate() {
        let positions = if param.mode == CallParamMode::Variadic {
            position..argument_count
        } else {
            position..(position + 1).min(argument_count)
        };
        if is_constructor
            || param.passing == Some(ParamPassing::ByVal)
            || (param.passing.is_none() && no_writeback)
        {
            effect.preserved_arguments.extend(positions.clone());
        }
        if transfers.contains(&CallValueEffect::ArgumentToResult(position)) {
            effect.arguments_to_result.extend(positions.clone());
        }
        if transfers.contains(&CallValueEffect::ArgumentToReceiver(position)) {
            effect.arguments_to_receiver.get_or_insert_with(Vec::new).extend(positions);
        }
    }
    effect.receiver_to_result = transfers.contains(&CallValueEffect::ReceiverToResult);
    effect.clear_receiver = transfers.contains(&CallValueEffect::ClearReceiver);
    effect.current_exception_to_result =
        transfers.contains(&CallValueEffect::CurrentExceptionToResult);
    effect.constructs_observable_state = is_constructor && !effect.arguments_to_result.is_empty();
    Some(effect)
}

impl<'db> InferenceContext<'db> {
    /// Inference over a body the database does not memoise under `owner`, such
    /// as a synthetic one: its flow is built from the body itself.
    pub fn new(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        Self::new_impl(db, file_id, owner, Self::own_flow(owner, body), true)
    }

    fn own_flow(owner: DefWithBodyId, body: &Arc<Body>) -> BodyFlow {
        BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)))
    }

    fn new_impl(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        owner: DefWithBodyId,
        flow: BodyFlow,
        with_body_env: bool,
    ) -> Self {
        let body = flow.body();
        let opts = db.env_options_for_file(file_id);
        let assignment_target_names = body
            .stmts_iter()
            .filter_map(|(_, stmt)| {
                let Stmt::Assign { target, .. } = stmt else { return None };
                let (_, name) = assignment_target_base(body, ExprId::from_idx(*target))?;
                Some(NormName::intern(name.as_str()))
            })
            .collect();
        let (possible_env, initial_st, initial_sf) = if !with_body_env {
            let (st, sf) = hir_def::execution_env::initial_server_mode_envs(
                hir_def::execution_env::EnvFlags::ALL,
            );
            (None, st, sf)
        } else {
            owner_possible_env_modes(db, file_id, owner)
        };
        let body_env = if !with_body_env {
            hir_def::execution_env::EnvFlags::EMPTY
        } else {
            match owner {
                DefWithBodyId::Method(local_id) => crate::method_environment::effective_method_env(
                    db,
                    hir_def::MethodId { module: hir_def::ModuleId { file_id }, local_id },
                    &opts,
                ),
                DefWithBodyId::ModuleCode => {
                    let metadata = db.module_metadata(hir_def::ModuleId { file_id });
                    db.file_compilation_context(file_id).map_or_else(
                        || hir_def::execution_env::module_code_env(&metadata, &opts),
                        |context| context.module_environment(&metadata),
                    )
                }
            }
        };
        let initial_dead_branch = possible_env.is_some_and(|possible| possible.is_empty());
        let initial_dead_mode = initial_dead_branch
            || (with_body_env && initial_st.is_empty() && initial_sf.is_empty());
        let mut scopes = BodyCompileScopes::default();
        collect_body_compile_scopes(
            body,
            body.body_stmts_typed(),
            PreprocBranchState {
                definite: body_env,
                possible: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
                server_true: initial_st,
                server_false: initial_sf,
                in_dead_branch: initial_dead_branch,
                in_dead_mode: initial_dead_mode,
            },
            &mut scopes,
        );
        let BodyCompileScopes {
            assignments: body_assignment_stmts,
            bindings: body_binding_stmts,
            statements: body_stmt_scopes,
            preproc_choices: _,
            server_mode: _,
            has_try: body_has_try,
        } = scopes;
        let dedup_scopes = |map: &FxHashMap<NormName, Vec<StmtId>>| {
            let mut out: FxHashMap<NormName, Vec<Option<CompileEnvScope>>> =
                FxHashMap::with_capacity_and_hasher(map.len(), Default::default());
            for (&name, stmts) in map {
                let mut unique = Vec::with_capacity(1);
                for stmt in stmts {
                    let scope = body_stmt_scopes.get(stmt).copied();
                    if !unique.contains(&scope) {
                        unique.push(scope);
                    }
                }
                out.insert(name, unique);
            }
            out
        };
        let body_assignment_scopes = dedup_scopes(&body_assignment_stmts);
        let body_binding_scopes = dedup_scopes(&body_binding_stmts);
        let param_names: FxHashSet<NormName> =
            body.params().map(|b| NormName::intern(body.binding(b).name.as_str())).collect();
        let body_binding_scope_stmts = body
            .stmts_iter()
            .flat_map(|(stmt_idx, stmt)| {
                let stmt_id = stmt_idx;
                if !body_stmt_scopes.contains_key(&stmt_id) {
                    return Vec::new();
                }
                let bindings: Vec<_> = match stmt {
                    Stmt::VarDecl { bindings } => {
                        bindings.iter().copied().map(BindingId::from_idx).collect()
                    }
                    Stmt::For { var, .. } | Stmt::ForEach { var, .. } => {
                        vec![BindingId::from_idx(*var)]
                    }
                    _ => Vec::new(),
                };
                bindings.into_iter().map(|binding| (binding, stmt_id)).collect()
            })
            .collect();
        Self {
            db,
            context_file_id: file_id,
            local_symbols: None,
            effective_extension: None,
            local_effective_returns: None,
            weaving_base: None,
            proceed_return: None,
            proceed_arity: None,
            owner,
            body: Arc::clone(body),
            flow,
            query_facts_deferred: false,
            reaching_defs_deferred: false,
            reaching_defs_skipped: Cell::new(false),
            reaching_defs_work_remaining: Cell::new(0),
            reaching_defs_work_spent: Cell::new(0),
            reaching_defs_since_cancel: Cell::new(0),
            var_types: FxHashMap::default(),
            reset_vars: rustc_hash::FxHashSet::default(),
            branch_write_depth: 0,
            branch_write_log: Vec::new(),
            implicit_locals: FxHashMap::default(),
            assigned_var_names: rustc_hash::FxHashSet::default(),
            assignment_target_names,
            shadowed_root_names: FxHashMap::default(),
            binding_types: FxHashMap::default(),
            expr_types: FxHashMap::default(),
            notify_constructor_environments: FxHashMap::default(),
            routed_env: None,
            diagnostics: Vec::new(),
            loop_depth: 0,
            implicit_database_reads: rustc_hash::FxHashSet::default(),
            assignment_targets: rustc_hash::FxHashSet::default(),
            bare_name_verdicts: FxHashMap::default(),
            body_assignment_stmts,
            body_binding_stmts,
            body_assignment_scopes,
            body_binding_scopes,
            param_names,
            body_binding_scope_stmts,
            body_stmt_scopes,
            proceed_base: None,
            expr_enclosing_stmt: std::cell::OnceCell::new(),
            body_written_names: std::cell::OnceCell::new(),
            body_loop_vars: std::cell::OnceCell::new(),
            body_has_try,
            live_cfg_vertices: None,
            reaching_cfg_vertices: FxHashMap::default(),
            bare_name_resolutions: FxHashMap::default(),
            indeterminate_bare_reads: FxHashSet::default(),
            assignment_target_resolutions: FxHashMap::default(),
            rejected_assignment_targets: FxHashSet::default(),
            local_reads: FxHashSet::default(),
            calls_with_unread_target: rustc_hash::FxHashSet::default(),
            checked_receivers: FxHashMap::default(),
            call_arg_bindings: Vec::new(),
            return_expr_ids: Vec::new(),
            user_call_targets: FxHashMap::default(),
            body_env,
            checked_env: opts.checked_environments,
            in_uncompiled_branch: false,
            possible_env: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
            possible_server_true: initial_st,
            possible_server_false: initial_sf,
            in_dead_branch: initial_dead_branch,
            in_dead_mode: initial_dead_mode,
            owner_is_dead: initial_dead_branch,
            uncompiled_stmts: Vec::new(),
            dead_stmts: Vec::new(),
            min_platform: db
                .min_platform_version()
                .and_then(|value| bsl_platform::PlatformVersion::parse_release(&value)),
            compat_mode: crate::compat_mode::effective_mode(
                db.compatibility_mode_for_file(file_id).as_deref(),
            ),
            global_exports: None,
            global_read_exports: None,
            torn_exports: Vec::new(),
            global_surface_partly_unknown: false,
            global_surface_incomplete: false,
            structure_shapes: FxHashMap::default(),
            map_key_facts: None,
            callee_module_env: FxHashMap::default(),
            local_callee_env: FxHashMap::default(),
            query_call_sites: Vec::new(),
            reading_bare_call_callee: false,
        }
    }

    /// Inference over a method's body; when `body` is the method's memoised
    /// body, its flow reads the method's memos.
    pub fn new_for_method(
        db: &'db dyn HirDatabase,
        method: MethodIdInput<'db>,
        body: &Arc<Body>,
    ) -> Self {
        let mid = method.method_id(db);
        let flow = BodyFlow::for_method(db, method, body);
        Self::new_impl(db, mid.module.file_id, DefWithBodyId::Method(mid.local_id), flow, true)
    }

    /// Inference over the module-level code of `file_id`; when `body` is its
    /// memoised body, its flow reads the module-code memos.
    pub fn new_for_module_code(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        body: &Arc<Body>,
    ) -> Self {
        let flow = BodyFlow::for_module_code(db, file_id, body);
        Self::new_impl(db, file_id, DefWithBodyId::ModuleCode, flow, true)
    }

    /// Inference over an effective `&ИзменениеИКонтроль` module: local bodies/symbols come
    /// from the spliced effective text (`local_symbols`), while metadata and cross-module
    /// resolution use the compiling extension's context. Same-module declarations keep
    /// their original identities, with an extension fallback for its own helpers. Pass
    /// `None` for a body the extension does not compile.
    pub fn new_effective(
        db: &'db dyn HirDatabase,
        base_file_id: FileId,
        ext_file_id: Option<FileId>,
        local_symbols: Arc<ModuleInterface>,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        // The effective module is assembled from two files, and a directive
        // computed against the base file's item tree may belong to a woven
        // method rather than the one being inferred — disable availability
        // checks rather than misattribute them.
        let mut ctx = Self::new_impl(db, base_file_id, owner, Self::own_flow(owner, body), false);
        ctx.context_file_id = ext_file_id.unwrap_or(base_file_id);
        ctx.local_symbols = Some(local_symbols);
        ctx.effective_extension = ext_file_id.map(hir_def::ModuleId::new);
        ctx
    }

    /// Inference over an extension module's OWN bodies under *weaving* (`&Вместо` /
    /// `&Перед` / `&После`): `context_file_id` stays the extension file (configuration /
    /// metadata resolution must key on the ext file), while bare same-module lookups that
    /// miss in the extension's own symbols fall back to `base_module`. Identical to
    /// [`Self::new`] apart from that fallback, threaded through [`Self::get_resolver`].
    pub fn new_weaving(
        db: &'db dyn HirDatabase,
        ext_file_id: FileId,
        base_module: hir_def::ModuleId,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        // A weaving interceptor's effective directive comes from the base
        // method it intercepts, unknown at this layer — no availability checks.
        let mut ctx = Self::new_impl(db, ext_file_id, owner, Self::own_flow(owner, body), false);
        ctx.weaving_base = Some(base_module);
        ctx
    }

    /// Second-pass effective inference: supply the effective return types of the module's
    /// own methods so bare same-module calls to changed methods resolve their *changed*
    /// body's return. See [`Self::local_effective_returns`].
    pub fn set_local_effective_returns(
        &mut self,
        returns: Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>>,
    ) {
        self.local_effective_returns = Some(returns);
    }

    /// Weaving inference of a `&Вместо` interceptor: supply the base method's return type so a
    /// bare `ПродолжитьВызов(...)` in this body types as the original method's result rather
    /// than the platform global's generic return. See [`Self::proceed_return`].
    pub fn set_proceed_return(&mut self, ty: TypeId) {
        self.proceed_return = Some(ty);
    }

    /// Weaving inference of a `&Вместо` interceptor: supply the base method's arity so a bare
    /// `ПродолжитьВызов(...)` in this body is validated as a call to that method (it re-enters
    /// it). See [`Self::proceed_arity`].
    pub fn set_proceed_arity(&mut self, required_count: usize, total_count: usize) {
        self.proceed_arity = Some((required_count, total_count));
    }

    /// The return type a call site sees once a documented cross-reference has been followed.
    ///
    /// Whether the slot names a target at all is NOT asked here — that was recorded when the
    /// documentation was parsed. Asking it again in terms of types would reintroduce the guesswork
    /// the recorded bit exists to avoid, and would get it wrong: a slot documented
    /// `Массив из см. X.Y` lowers to an array of the permissive type, not to it. The one test on
    /// `resolved` below is a different question — whether replacing it would take something away.
    ///
    /// Applied UNDER [`Self::effective_local_return`], so an extension that supplies its own
    /// return still wins: effective and weaving inference are out of scope here.
    fn documented_return(&self, method_id: hir_def::MethodId, resolved: TypeId) -> TypeId {
        // Never over keys a BODY proved. Where the two doc-parsers disagree — a one-line
        // `Возвращаемое значение: см. Цель.Метод` is such a place — the signature falls back to
        // what the body proves, and replacing that would take keys away from the caller.
        //
        // The test is on the origin of those keys, not on their presence: a slot documented
        // `Структура:` with a field `* Поле - см. X.Y` also arrives here carrying fields, and it is
        // exactly the slot the resolved answer improves.
        if crate::lower::doc_structure::has_body_proven_structure(self.db, resolved) {
            return resolved;
        }
        crate::doc_see::doc_see_signature_query(
            self.db,
            hir_def::MethodIdInput::new(self.db, method_id),
        )
        .ret
        .unwrap_or(resolved)
    }

    /// In effective inference, prefer a LOCAL method's CHANGED-body return over the value
    /// materialised by the base-keyed `resolve_*` paths (which re-derive the base body).
    /// The declaration's identity, rather than its compilation context, owns that return.
    fn effective_local_return(&self, method_id: hir_def::MethodId) -> Option<TypeId> {
        self.effective_local_entry(method_id)
            .map(|entry| entry.ty)
            .filter(|ret| !self.is_unknown(*ret))
    }

    fn effective_local_entry(&self, method_id: hir_def::MethodId) -> Option<EffectiveReturn> {
        let local = self
            .local_symbols
            .as_ref()
            .map_or(method_id.module.file_id == self.context_file_id, |symbols| {
                symbols.find_method_by_id(method_id).is_some()
            });
        if !local {
            return None;
        }
        self.local_effective_returns.as_ref()?.get(&method_id.local_id).copied()
    }

    /// Lazily build both usage projections of the complete user global surface.
    fn global_export_map(&mut self) -> Arc<FxHashMap<NormName, GlobalCallableExport>> {
        if let Some(map) = &self.global_exports {
            return Arc::clone(map);
        }
        let resolver = self.get_resolver();
        let common = resolver.global_common_module_exports(self.db);
        let application = resolver.application_module_exports(self.db);
        self.global_surface_incomplete = !common.is_complete() || !application.is_complete();
        self.global_surface_partly_unknown =
            common.gaps.iter().chain(application.gaps.iter()).any(|gap| {
                matches!(
                    gap,
                    hir_def::resolver::GlobalSurfaceGap::UnreadBody { .. }
                        | hir_def::resolver::GlobalSurfaceGap::UnreadApplicationModule { .. }
                )
            });

        self.torn_exports = common.torn_exports;
        self.torn_exports.extend(application.torn_exports);
        let mut callables: FxHashMap<NormName, GlobalCallableExport> = FxHashMap::default();
        let mut readable: FxHashMap<NormName, GlobalReadableExport> = FxHashMap::default();
        for entry in common.entries.into_iter().chain(application.entries) {
            let key = NormName::intern(entry.name.as_str());
            if entry.capabilities.callable == Some(true) {
                if let hir_def::resolver::GlobalExportDefinition::Method(method) = entry.definition
                {
                    let variant = GlobalCallableVariant { method, host: entry.host };
                    match callables.entry(key) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(GlobalCallableExport { variants: vec![variant] });
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot)
                            if slot.get().variants.iter().all(|v| {
                                matches!(
                                    v.host,
                                    hir_def::resolver::GlobalExportHost::ApplicationModule(_)
                                )
                            }) && matches!(
                                entry.host,
                                hir_def::resolver::GlobalExportHost::ApplicationModule(_)
                            ) =>
                        {
                            slot.get_mut().variants.push(variant);
                        }
                        std::collections::hash_map::Entry::Occupied(_) => {}
                    }
                }
            }
            if entry.capabilities.readable_as_value == Some(true) {
                let availability = match entry.host {
                    hir_def::resolver::GlobalExportHost::CommonModule => {
                        hir_def::execution_env::EnvFlags::ALL
                    }
                    hir_def::resolver::GlobalExportHost::ApplicationModule(kind) => {
                        self.application_export_env(kind)
                    }
                };
                readable
                    .entry(key)
                    .and_modify(|export| {
                        export.availability = export.availability.union(availability)
                    })
                    .or_insert(GlobalReadableExport { availability });
            }
        }
        let callables = Arc::new(callables);
        self.global_exports = Some(Arc::clone(&callables));
        self.global_read_exports = Some(Arc::new(readable));
        callables
    }

    fn global_read_export(&mut self, name: &Name) -> Option<GlobalReadableExport> {
        self.global_export_map();
        self.global_read_exports.as_ref()?.get(&NormName::intern(name.as_str())).copied()
    }

    fn application_export_env(
        &self,
        kind: hir_def::ApplicationModuleKind,
    ) -> hir_def::execution_env::EnvFlags {
        let metadata = hir_def::ModuleMetadata::unknown(kind.module_type());
        hir_def::execution_env::module_base_env(
            &metadata,
            &self.db.env_options_for_file(self.context_file_id),
        )
    }

    /// Whether `decl` is not dropped by a preprocessor contradiction and can compile in at least
    /// one `(env, server)` mode reachable by the current statement.
    fn is_method_reachable_here(&self, decl: &hir_def::module_interface::MethodDecl) -> bool {
        !decl.preproc_contradiction
            && (self.possible_env.is_empty()
                || (decl.preproc_env | decl.preproc_undecided).intersects(self.possible_env))
            && ((self.possible_server_true.is_empty() && self.possible_server_false.is_empty())
                || decl.preproc_server_true.intersects(self.possible_server_true)
                || decl.preproc_server_false.intersects(self.possible_server_false))
    }

    /// All declarations of `name` in this module (or its effective extension / weaving base)
    /// that are reachable in the current compilation mode.
    fn find_reachable_local_methods(
        &self,
        name: &Name,
    ) -> Vec<Arc<hir_def::module_interface::MethodDecl>> {
        let key = NormName::intern(name.as_str());
        let mut out = Vec::new();
        let collect_in_module =
            |module: hir_def::ModuleId,
             out: &mut Vec<Arc<hir_def::module_interface::MethodDecl>>| {
                if self.db.interface_method_named(module, name).is_none() {
                    return;
                }
                let mut ordinal = 0u32;
                while let Some(decl) = self.db.interface_method(hir_def::MethodId {
                    module,
                    local_id: hir_def::MethodKey { name: key, ordinal },
                }) {
                    if self.is_method_reachable_here(&decl) {
                        out.push(decl);
                    }
                    ordinal += 1;
                }
            };
        match &self.local_symbols {
            Some(symbols) => {
                for m in symbols.find_methods(name) {
                    if self.is_method_reachable_here(m) {
                        out.push(Arc::new(m.clone()));
                    }
                }
                if out.is_empty() {
                    if let Some(ext) = self.effective_extension {
                        collect_in_module(ext, &mut out);
                    }
                }
            }
            None => collect_in_module(hir_def::ModuleId::new(self.context_file_id), &mut out),
        }
        if out.is_empty() {
            if let Some(base) = self.weaving_base {
                collect_in_module(base, &mut out);
            }
        }
        out
    }

    /// The first declaration of `name` in this module (or its effective extension / weaving base)
    /// that is reachable in this body's compilation environment.
    fn find_reachable_local_method(
        &self,
        name: &Name,
    ) -> Option<Arc<hir_def::module_interface::MethodDecl>> {
        self.find_reachable_local_methods(name).into_iter().next()
    }

    /// Whether `name` is a reachable method of the current module (or, under weaving, its paired
    /// base) — a same-module method takes precedence over the global context, so the
    /// bare global-export and builtin paths must defer to it.
    fn bare_module_method_exists(&self, name: &Name) -> bool {
        self.find_reachable_local_method(name).is_some()
    }

    /// Resolve a bare `Имя(...)` call against the exported methods of the visible global
    /// common modules. Returns the call's result type when `name` is such an export,
    /// running the full call contract — argument-count validation and parameter bindings —
    /// exactly as a qualified `Модуль.Имя(...)` call would, but without the qualified-only
    /// `RedundantAccessToObjectTwoLevel` lint (there is no redundant receiver to flag).
    fn resolve_bare_global_export(
        &mut self,
        name: &Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        let export = self.global_export_map().get(&NormName::intern(name.as_str())).cloned()?;
        let primary = *export.variants.first()?;

        match primary.host {
            hir_def::resolver::GlobalExportHost::CommonModule => {
                self.check_common_module_callee_env(callee, None, primary.method.module);
            }
            hir_def::resolver::GlobalExportHost::ApplicationModule(_) => {
                let availability = export.variants.iter().fold(
                    hir_def::execution_env::EnvFlags::EMPTY,
                    |env, variant| match variant.host {
                        hir_def::resolver::GlobalExportHost::ApplicationModule(kind) => {
                            env | self.application_export_env(kind)
                        }
                        hir_def::resolver::GlobalExportHost::CommonModule => env,
                    },
                );
                self.check_member_env(callee, name, availability, EnvMemberKind::Method);
            }
        }

        for arg in args {
            self.infer_expr(*arg);
        }

        let signatures = export
            .variants
            .iter()
            .filter_map(|variant| {
                let method_symbol = self.db.interface_method(variant.method)?;
                let signature = crate::method_resolution::materialise_signature_enriched(
                    self.db,
                    variant.method,
                    &method_symbol,
                );
                Some((variant.method, signature))
            })
            .collect::<Vec<_>>();
        let (method_id, signature) = signatures.first()?;
        self.user_call_targets
            .insert(callee, signatures.iter().map(|(method, _)| *method).collect());
        self.expr_types.insert(callee, self.db.unknown());

        // Two branches, and both must be served. The multi-variant one returns before any call
        // candidate is built, so a substitution made only where `primary_return` is passed would
        // leave every bare name with more than one global export on tier 1.
        if signatures.len() > 1 {
            let returns = signatures
                .iter()
                .map(|(method, signature)| {
                    self.effective_local_return(*method)
                        .unwrap_or_else(|| self.documented_return(*method, signature.ret))
                })
                .collect();
            return Some(self.db.union(returns));
        }

        let return_ty = self
            .effective_local_return(*method_id)
            .unwrap_or_else(|| self.documented_return(*method_id, signature.ret));
        let candidates =
            crate::user_call_candidates::for_resolved_method(self.db, *method_id, return_ty)
                .ok()?;
        Some(self.record_candidate_call_arg_binding(callee, args, candidates))
    }

    fn push_inference_diagnostic(&mut self, diag: InferenceDiagnostic) {
        let key = match &diag {
            InferenceDiagnostic::ImplicitDatabaseRead { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedName { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedMethodCall { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedBareCall { expr, .. } => *expr,
            InferenceDiagnostic::MismatchedArgCount { call_expr, .. } => *call_expr,
            InferenceDiagnostic::TypeMismatch { expr, .. }
            | InferenceDiagnostic::PropertyAssignmentTypeMismatch { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedField { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedMetadataPath { expr, .. } => *expr,
            InferenceDiagnostic::ReadOnlyPropertyAssignment { lhs, .. } => *lhs,
            InferenceDiagnostic::GlobalPropertyNotWritable { lhs, .. } => *lhs,
            InferenceDiagnostic::DeprecatedPlatformMember { expr, .. } => *expr,
            InferenceDiagnostic::RedundantAccessToObjectTwoLevel { expr, .. } => *expr,
            InferenceDiagnostic::MissedRequiredParameterCommonModule { expr, .. } => *expr,
            InferenceDiagnostic::MissedRequiredParameterManagerModule { expr, .. } => *expr,
            InferenceDiagnostic::RedundantAccessToObjectThreeLevel { expr, .. } => *expr,
            InferenceDiagnostic::UnknownTypeInNew { expr, .. } => *expr,
            InferenceDiagnostic::UnavailableInEnvironment { expr, .. } => *expr,
            InferenceDiagnostic::PlatformMemberNewerThanMinVersion { expr, .. } => *expr,
            InferenceDiagnostic::PlatformMemberHiddenByCompatibilityMode { expr, .. } => *expr,
            InferenceDiagnostic::ModuleAccessibility { expr, .. } => *expr,
            InferenceDiagnostic::GuardedCall { expr, .. } => *expr,
            InferenceDiagnostic::UninitializedRead { expr, .. } => *expr,
        };
        if self.body.is_recovered(key) {
            return;
        }
        // `Name::missing()` is a lowering placeholder when no method name was parsed (e.g.
        // a trailing dot or a `.` after a constructor wrapped in a parser `ERROR` node).
        // Method-level verdicts have no written method name to judge, whereas receiver-level
        // verdicts (`ReceiverNotResolved`, `ReceiverNameAbsent`) judge only the receiver.
        if is_missing_method_name_diagnostic(&diag) {
            return;
        }
        // The platform drops a `#Если` branch nothing compiles before it reads a single
        // argument there, so a parameter left out of such a call misses nothing. An
        // undecidable condition or an unknown body environment may still compile it.
        if self.in_dead_branch
            && matches!(
                diag,
                InferenceDiagnostic::MissedRequiredParameterCommonModule { .. }
                    | InferenceDiagnostic::MissedRequiredParameterManagerModule { .. }
            )
        {
            return;
        }
        // The platform drops a `#Если` branch nothing compiles, so unresolved name,
        // bare-call, and unresolved-receiver diagnostics are withheld there.
        if self.in_dead_branch
            && matches!(
                diag,
                InferenceDiagnostic::UnresolvedName { .. }
                    | InferenceDiagnostic::UnresolvedBareCall { .. }
                    | InferenceDiagnostic::UnresolvedMethodCall {
                        kind: UnresolvedMethodKind::ReceiverNameAbsent
                            | UnresolvedMethodKind::ReceiverNotResolved,
                        ..
                    }
            )
        {
            return;
        }
        // A call whose target body could not be read gets no "unresolved" verdict from
        // ANY later attempt: resolution continues past the unread module (the platform
        // surface of a manager or object does not live in the user module, and losing
        // it would cost the receiver's type), but nothing it fails to find afterwards
        // is evidence about the call.
        if matches!(diag, InferenceDiagnostic::UnresolvedMethodCall { .. })
            && self.calls_with_unread_target.contains(&key)
        {
            return;
        }
        if matches!(diag, InferenceDiagnostic::ImplicitDatabaseRead { .. })
            && !self.implicit_database_reads.insert(key)
        {
            return;
        }
        self.diagnostics.push(diag);
    }

    fn is_object_reference(&self, ty: TypeId) -> bool {
        use bsl_metadata::MdoType;

        let mdo = match self.db.lookup_type(ty) {
            TypeKind::MetadataRef(facet) => facet.kind.ref_mdo_type(),
            TypeKind::AnyMetadataRef { mdo_type } => Some(*mdo_type),
            TypeKind::Union(arms) => {
                return arms.iter().all(|arm| self.is_object_reference(*arm));
            }
            _ => None,
        };
        matches!(
            mdo,
            Some(
                MdoType::Catalog
                    | MdoType::Document
                    | MdoType::ExchangePlan
                    | MdoType::ChartOfAccounts
                    | MdoType::ChartOfCharacteristicTypes
                    | MdoType::ChartOfCalculationTypes
                    | MdoType::BusinessProcess
                    | MdoType::Task
            )
        )
    }

    fn platform_read_call_is_resolved(&self, callee: ExprId, allow_builtin: bool) -> bool {
        use crate::call_resolution::CallSelection;

        let Some(binding) = self.call_arg_bindings.last().filter(|b| b.call_expr == callee) else {
            return false;
        };
        let accepted = |id: &crate::call_resolution::CandidateId| {
            id.is_platform() || (allow_builtin && id.is_builtin())
        };
        match &binding.candidate.resolution.selection {
            CallSelection::Unique { candidate } => accepted(candidate),
            CallSelection::Ambiguous { candidates } => candidates.iter().all(accepted),
            CallSelection::Rejected(_) => false,
        }
    }

    fn is_unknown(&self, id: TypeId) -> bool {
        id == self.db.unknown()
    }

    /// The arms of `inferred` that a check proving `checked` leaves standing, or `None` when
    /// none is assignable to it. `Результат` of `Выполнить()` is a query result or
    /// `Неопределено`, and `ТипЗнч(Результат) = Тип("РезультатЗапроса")` keeps the first arm
    /// whole, columns included; a type nothing resolves proves nothing and confirms nothing.
    fn confirmed_by_type_check(&self, inferred: TypeId, checked: TypeId) -> Option<TypeId> {
        if self.is_unknown(inferred) || self.is_unknown(checked) {
            return None;
        }
        // Assignability would confirm `Null`, `Never` and metadata references: the check proves
        // the runtime type, which the platform name settles.
        let arms: Vec<TypeId> = match self.db.lookup_type(inferred) {
            TypeKind::Union(arms) => arms.iter().copied().collect(),
            _ => vec![inferred],
        };
        let kept = crate::narrow::confirmed_arms(self.db, &arms, checked);
        match *kept {
            [] => None,
            [only] => Some(only),
            _ => Some(self.db.union(kept.to_vec())),
        }
    }

    /// A write that gives the local `ty` from here on in walk order.
    fn record_local_type(&mut self, name: NormName, ty: TypeId) {
        if self.branch_write_depth > 0 {
            self.branch_write_log.push(branch_flow::BranchWriteEntry {
                name,
                prev_ty: self.var_types.get(&name).copied(),
                prev_reset: self.reset_vars.contains(&name),
                kind: branch_flow::BranchWriteKind::Typed(ty),
            });
        }
        self.reset_vars.remove(&name);
        self.var_types.insert(name, ty);
    }

    /// A write whose value has no type. The local stops reading as whatever an earlier
    /// write made it; a local never typed before is left to bare-name resolution as it was.
    fn reset_local_type(&mut self, name: NormName) {
        if self.branch_write_depth > 0 {
            self.branch_write_log.push(branch_flow::BranchWriteEntry {
                name,
                prev_ty: self.var_types.get(&name).copied(),
                prev_reset: self.reset_vars.contains(&name),
                kind: branch_flow::BranchWriteKind::Reset,
            });
        }
        if self.var_types.contains_key(&name) {
            self.reset_vars.insert(name);
        }
    }

    fn is_undefined(&self, id: TypeId) -> bool {
        id == self.db.undefined()
    }

    fn exact_platform_owner(&self, ty: TypeId) -> Option<Name> {
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(ty) else {
            return None;
        };
        Some(Name::new(facet.name.as_str()))
    }

    /// Report a resolved platform member that is missing from some of the
    /// environments this body runs in. Free when nothing is wrong: one u8
    /// mask compare against availability already carried by the lookup
    /// result. `#Если` branches narrow the body mask per their condition
    /// (see the `Stmt::PreprocIf` arm); the check is skipped when either
    /// side is unknown.
    fn check_member_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        member_env: hir_def::execution_env::EnvFlags,
        member_kind: EnvMemberKind,
    ) {
        if self.body_env.is_empty() || member_env.is_empty() {
            return;
        }
        let missing = self.body_env.without(member_env) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnavailableInEnvironment {
            expr,
            name: name.clone(),
            member_kind,
            missing,
        });
    }

    /// Report `Новый <Имя>` whose name the platform does not know. Silent unless the
    /// served help lists the platform's types in full and is not older than the
    /// project's target release (a newer release may add types the list lacks),
    /// and where nothing compiles the code.
    fn check_unknown_constructed_type(&mut self, expr: ExprId, name: &Name) {
        let raw = name.as_str();
        if raw.is_empty()
            || raw.contains('.')
            || self.in_uncompiled_branch
            || self.in_dead_branch
            || self.module_compiles_nowhere()
            || !TyLoweringContext::bare_name_is_unmodelled(raw)
            || crate::platform_type_name::is_known_non_corpus_type_name(raw)
            || crate::platform_type_name::is_legacy_platform_type_name(raw)
        {
            return;
        }
        let platform = bsl_platform::PlatformDataInner::instance();
        let target = self.db.target_platform_version();
        let removed_type =
            platform.get_type(raw).is_some_and(|ty| ty.is_removed_in(target.as_deref()));
        if !platform.serves_complete_type_list()
            || (!removed_type
                && (platform.get_type(raw).is_some() || !platform.get_constructors(raw).is_empty()))
        {
            return;
        }
        let served = platform.help_origin().and_then(|origin| origin.platform_version.as_deref());
        if !served_help_covers_target(served, target.as_deref()) {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnknownTypeInNew {
            expr,
            name: name.clone(),
        });
    }

    /// The release this module must still compile on: the project's
    /// `min_platform_version`. The compatibility mode does not lower it — a mode
    /// hides 30 named globals at measured thresholds, not everything newer than
    /// the mode — and is judged by its own check, [`Self::check_compat_mode`].
    fn effective_min_platform(&self) -> Option<bsl_platform::PlatformVersion> {
        self.min_platform
    }

    /// Report a resolved platform member that `introduced` dates after the
    /// effective minimum release. Silent when either version is unknown and where
    /// nothing compiles the code (an uncompiled `#Если` branch, a method or a module
    /// compiled nowhere) — the same places a missing name cannot fail the module.
    fn check_min_platform(
        &mut self,
        expr: ExprId,
        name: &Name,
        introduced: impl FnOnce() -> Option<bsl_platform::PlatformVersion>,
    ) {
        let Some(minimum) = self.effective_min_platform() else {
            return;
        };
        let Some(introduced) = introduced() else {
            return;
        };
        if !introduced.release_newer_than(minimum) {
            return;
        }
        if self.in_uncompiled_branch || self.in_dead_branch || self.module_compiles_nowhere() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::PlatformMemberNewerThanMinVersion {
            expr,
            name: name.clone(),
            introduced,
            minimum,
        });
    }

    /// Report a platform name the compatibility mode hides: `visible_from` is the
    /// first mode that sees it ([`crate::compat_mode`]). Silent without a known mode,
    /// in an uncompiled `#Если` branch and in a module compiled nowhere.
    fn check_compat_mode(
        &mut self,
        expr: ExprId,
        name: &Name,
        visible_from: impl FnOnce() -> Option<bsl_platform::PlatformVersion>,
    ) {
        let Some(mode) = self.compat_mode else {
            return;
        };
        let Some(visible_from) = visible_from() else {
            return;
        };
        if !visible_from.release_newer_than(mode) {
            return;
        }
        if self.in_uncompiled_branch || self.module_compiles_nowhere() {
            return;
        }
        self.push_inference_diagnostic(
            InferenceDiagnostic::PlatformMemberHiddenByCompatibilityMode {
                expr,
                name: name.clone(),
                mode,
                visible_from,
            },
        );
    }

    /// [`Self::check_compat_mode`] for a property of a value typed as exactly one
    /// platform type.
    fn check_compat_mode_type_member(&mut self, expr: ExprId, receiver_ty: TypeId, member: &Name) {
        if self.compat_mode.is_none() {
            return;
        }
        // `Новый Запрос` is typed as the query kind, not as a plain platform object.
        let owner = match self.db.lookup_type(receiver_ty) {
            TypeKind::Query { .. } => Some(Name::new("Запрос")),
            _ => self.exact_platform_owner(receiver_ty),
        };
        let Some(owner) = owner else {
            return;
        };
        self.check_compat_mode(expr, member, || {
            crate::compat_mode::hidden_type_member(owner.as_str(), member.as_str())
        });
    }

    /// [`Self::check_min_platform`] for a member of `receiver_ty`, judged only when
    /// the receiver is exactly one platform type.
    fn check_min_platform_type_member(
        &mut self,
        expr: ExprId,
        receiver_ty: TypeId,
        member: &Name,
        is_property: bool,
    ) {
        if self.min_platform.is_none() {
            return;
        }
        let Some(owner) = self
            .exact_platform_owner(receiver_ty)
            .or_else(|| self.closed_platform_type_candidate(receiver_ty).map(|n| Name::new(&n)))
        else {
            return;
        };
        self.check_min_platform(expr, member, || {
            crate::min_platform::type_member(owner.as_str(), member.as_str(), is_property)
        });
    }

    fn is_platform_member_removed(&self, ty: TypeId, member: &Name, is_property: bool) -> bool {
        let target = self.db.target_platform_version();
        let Some(target) = target.as_deref() else {
            return false;
        };
        let Some(owner) = self.closed_platform_type_candidate(ty) else {
            return false;
        };
        let data = bsl_platform::PlatformDataInner::instance();
        if is_property {
            data.get_property(&owner, member.as_str())
                .is_some_and(|prop| prop.is_removed_in(Some(target)))
        } else {
            data.get_method(&owner, member.as_str())
                .is_some_and(|method| method.is_removed_in(Some(target)))
        }
    }

    /// True when a bare manager-collection name is shadowed by a user symbol
    /// and thus does not denote the platform global: a body binding (`Перем`,
    /// parameter, loop variable), a module-level variable or method, a form
    /// attribute or form-self property, an implicit `ЭтотОбъект`/record-set
    /// member, or a workspace common module.
    ///
    /// A plain assignment does NOT shadow. `Справочники = Новый Структура` does
    /// not declare a local: the name belongs to a Global-context property, and
    /// the platform refuses the write rather than creating a variable, so the
    /// name keeps denoting the collection throughout the body. Only a DECLARED
    /// owner takes it. Shadowing is preprocessor-blind, like every other
    /// shadowing decision in inference.
    fn manager_collection_shadowed(&mut self, name: &Name) -> bool {
        self.body_declares_binding(name) || self.bare_global_claimed(name)
    }

    /// `bare_global_name_claim` found an owner of `name` outside the body.
    fn bare_global_claimed(&mut self, name: &Name) -> bool {
        let key = NormName::intern(name.as_str());
        if let Some(cached) = self.shadowed_root_names.get(&key) {
            return *cached;
        }
        let resolver = self.get_resolver();
        let claimed = crate::platform_global_lookup::bare_global_name_claim(
            self.db,
            &resolver,
            None,
            name,
            self.body_env,
        )
        .is_some();
        self.shadowed_root_names.insert(key, claimed);
        claimed
    }

    /// Environment check for a bare manager-collection root (`Справочники`,
    /// `Перечисления`, …). The mask compare runs first, so on the available
    /// path — every server-side body — no shadowing lookups happen at all;
    /// the resolver is consulted only when a verdict is about to be issued.
    fn check_manager_collection_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        mdo_type: bsl_metadata::MdoType,
    ) {
        let member_env = crate::platform_global_lookup::manager_collection_env(mdo_type);
        if self.body_env.is_empty() || member_env.is_empty() {
            return;
        }
        if (self.body_env.without(member_env) & self.checked_env).is_empty() {
            return;
        }
        if self.manager_collection_shadowed(name) {
            return;
        }
        self.check_member_env(expr, name, member_env, EnvMemberKind::GlobalProperty);
    }

    /// The type name a `Новый(...)` names by value, trimmed once here so every
    /// consumer below sees the same spelling. A `Тип(...)` wrapper counts only
    /// when it really is the platform function: a nearer declaration takes the
    /// name over, in the Local → Module → Global-CM → Platform order the call
    /// path itself applies.
    fn constructed_type_name<'b>(&mut self, body: &'b Body, arg: ExprIdx) -> Option<&'b str> {
        if let Some(text) = crate::type_literal::bare_string_literal(body, arg) {
            return Some(text.trim());
        }
        let (callee, text) = crate::type_literal::type_ctor_literal(body, arg)?;
        if self.is_call_name_shadowed(callee) {
            return None;
        }
        Some(text.trim())
    }

    /// The one member of a platform method's return union that its `Тип`
    /// argument names. Collections that create items of several kinds
    /// (`Элементы.Добавить(Имя, Тип("ГруппаФормы"), Родитель)`,
    /// `Отбор.Элементы.Добавить(Тип("ЭлементОтбораКомпоновкиДанных"))`, …)
    /// document the result as the union of every kind they can create, while
    /// the call creates exactly the kind it was asked for. Keeping the union
    /// makes the result unusable as an argument whose slot admits only some of
    /// the kinds — a group created to be a `Родитель` is rejected because a
    /// field could not be one.
    ///
    /// Only a literal `Тип("X")` decides, and only when X is one of the
    /// documented kinds: the platform rejects any other type at runtime, so a
    /// name outside the union is a different defect, not a reason to trust it.
    /// Only platform signatures reach this: a user method is bound before the
    /// platform lookup, and its documented `Тип` parameter would promise
    /// nothing about the result anyway.
    fn return_selected_by_type_argument(
        &mut self,
        body: &Body,
        signature: &crate::call_resolution::CallSignature,
        args: &[ExprIdx],
    ) -> Option<TypeId> {
        let TypeKind::Union(members) = self.db.lookup_type(signature.return_ty) else {
            return None;
        };
        let type_param = self.db.type_descriptor();
        let admits_type_param = |ty: TypeId| {
            ty == type_param
                || matches!(self.db.lookup_type(ty), TypeKind::Union(arms) if arms.contains(&type_param))
        };
        let position = signature.params.iter().position(|param| admits_type_param(param.ty))?;
        let named = self.literal_type_argument(body, *args.get(position)?)?;
        members
            .iter()
            .any(|member| crate::subtype::is_assignable(self.db, named, *member))
            .then_some(named)
    }

    /// [`Self::return_selected_by_type_argument`] applied to every signature,
    /// so overload selection and the call's recorded binding agree on it.
    fn select_returns_by_type_argument(
        &mut self,
        candidates: &mut crate::call_resolution::CallCandidateSet,
        args: &[ExprIdx],
    ) {
        let body = Arc::clone(&self.body);
        for signature in candidates.signatures_mut() {
            if let Some(selected) = self.return_selected_by_type_argument(&body, signature, args) {
                signature.return_ty = selected;
            }
        }
    }

    /// The type a literal `Тип("X")` argument names, when `Тип` is the platform
    /// function and X lowers to a known type.
    fn literal_type_argument(&mut self, body: &Body, arg: ExprIdx) -> Option<TypeId> {
        let (callee, text) = crate::type_literal::type_ctor_literal(body, arg)?;
        if self.is_call_name_shadowed(callee) {
            return None;
        }
        let named = crate::lower::type_string::lower_constructed_type_name_typeid(self.db, text);
        (named != self.db.unknown()).then_some(named)
    }

    /// The result of `Соответствие.Получить("ключ")` when the body's own construction proves the
    /// key's value types (see [`crate::map_keys`]), or else when the receiver's type carries the
    /// key from documentation. `None` keeps the platform signature.
    fn map_key_answer(
        &mut self,
        call_expr: ExprId,
        base_id: ExprId,
        receiver_ty: TypeId,
        method_name: &Name,
        args: &[ExprId],
    ) -> Option<TypeId> {
        if !self.db.map_key_types_enabled()
            || !crate::method_lookup::is_platform_name(method_name, "Получить", "Get")
        {
            return None;
        }
        let [key] = args else { return None };
        let Expr::Literal(Literal::String(key)) = self.body.expr(*key) else { return None };
        let TypeKind::Map(facet) = self.db.lookup_type(receiver_ty) else { return None };
        let facts = self.map_key_facts.as_ref()?;
        if let Some(answer) = facts.answer(call_expr) {
            return Some(crate::map_keys::answer_type(self.db, answer));
        }

        let entries = facet.entries.clone()?;
        // The same folding that merged the documented items, so a lookup lands on the key the
        // merge built.
        let key = key.fold_lower();
        if !self.documented_map_receiver_is_intact(base_id) {
            return None;
        }
        let field = entries.fields.iter().find(|field| field.name.fold_lower() == key)?;
        if matches!(self.db.lookup_type(field.ty), TypeKind::Unknown) {
            return None;
        }
        // A documented key is not proven present.
        Some(self.db.union(vec![field.ty, self.db.undefined()]))
    }

    /// Whether the receiver still holds the map its documented type describes: a call result, or a
    /// name the body neither mutates, lets escape, nor reassigns. A local must have taken its value
    /// from a call: one copied from another name shares that name's map, and a mutation through
    /// the other name would be invisible here.
    fn documented_map_receiver_is_intact(&mut self, base_id: ExprId) -> bool {
        let name = match self.body.expr(base_id) {
            Expr::Call { .. } | Expr::MethodCall { .. } => return true,
            Expr::Path(name) => name.clone(),
            _ => return false,
        };
        let Some(facts) = self.map_key_facts.as_ref() else { return false };
        let stats = facts.name_stats(&name);
        if facts.opaque() || stats.touched || stats.written {
            return false;
        }
        let folded = name.as_str().fold_lower();
        let is_param = self
            .body
            .params()
            .any(|binding| self.body.binding(binding).name.as_str().fold_lower() == folded);
        if is_param {
            stats.assignments == 0
        } else {
            stats.assignments <= 1 && !stats.aliased && !self.owned_outside_body(&name)
        }
    }

    /// The result of the managed form's own `РеквизитФормыВЗначение(Имя[, Тип])`:
    /// the platform documents it as `Произвольный`, while the value is fixed by the
    /// call — by a literal `Тип` argument when one is given, otherwise by the
    /// declared type of the attribute the literal name points at.
    ///
    /// A second argument that is not a recognisable literal decides the type at
    /// run time, so it leaves the result unknown rather than falling back to the
    /// attribute: the two may legitimately differ.
    fn form_attribute_to_value_return(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
    ) -> Option<TypeId> {
        let method = bsl_platform::PlatformData::instance()
            .get_method(crate::form_self::FORM_TYPE_NAME, name.as_str())?;
        if method.english_name != "FormAttributeToValue" {
            return None;
        }
        let resolver = self.get_resolver();
        if !crate::this_object::is_managed_form_module(self.db, &resolver) {
            return None;
        }
        let body = Arc::clone(&self.body);
        if let Some(type_arg) = args.get(1) {
            if !matches!(body.expr(*type_arg), Expr::Missing) {
                return self.literal_type_argument(&body, type_arg.to_idx());
            }
        }
        let attribute = crate::type_literal::bare_string_literal(&body, args.first()?.to_idx())?;
        crate::form_attr::resolve_form_attribute_value(self.db, &resolver, attribute)
    }

    fn proven_platform_global_calls(&mut self) -> FxHashSet<ExprId> {
        self.global_export_map();
        if !self.db.workspace_load_complete()
            || self.global_surface_incomplete
            || self.implicit_self_surface_blocks_global_call_proof()
        {
            return FxHashSet::default();
        }
        let calls: Vec<_> = self
            .body
            .exprs_iter()
            .filter_map(|(call, expression)| {
                let Expr::Call { callee, args } = expression else { return None };
                let callee = ExprId::from_idx(*callee);
                let Expr::Path(name) = self.body.expr(callee) else { return None };
                (!self.body.is_recovered(call) && !self.body.is_recovered(callee))
                    .then(|| (callee, name.clone(), args.len()))
            })
            .collect();
        calls
            .into_iter()
            .filter_map(|(callee, name, argument_count)| {
                (platform_global_is_callable(&name)
                    && !self.is_call_name_shadowed(&name)
                    && !self.bare_receiver_shadows_global_call(&name, argument_count))
                .then_some(callee)
            })
            .collect()
    }

    fn proven_call_effects(&mut self) -> FxHashMap<ExprId, CallEffect> {
        let globals = self.proven_platform_global_calls();
        let mut walk = PathWalk {
            inferred_leaves: true,
            weigh_possible_writes: true,
            require_known_on_every_path: true,
            call_bindings: self
                .call_arg_bindings
                .iter()
                .enumerate()
                .map(|(index, binding)| (binding.call_expr, index))
                .collect(),
            ..PathWalk::default()
        };
        let platform = bsl_platform::PlatformData::instance();
        self.body
            .exprs_iter()
            .filter_map(|(call, expression)| {
                if self.body.is_recovered(call) {
                    return None;
                }
                let effect = match expression {
                    Expr::Call { callee, args } => {
                        let callee = ExprId::from_idx(*callee);
                        if self.body.is_recovered(callee) {
                            return None;
                        }
                        match self.body.expr(callee) {
                            Expr::Field { .. } => self.proven_method_effect(call, &mut walk),
                            Expr::Path(_) if globals.contains(&callee) => {
                                let signature = self.bound_call_signature(callee, &walk)?;
                                let CandidateId::Builtin {
                                    callable: BuiltinCallableId::PlatformGlobal(id),
                                    ..
                                } = signature.id
                                else {
                                    return None;
                                };
                                proven_signature_effect(
                                    CallValueEffectTarget::GlobalFunction(id),
                                    signature,
                                    args.len(),
                                )
                            }
                            _ => return None,
                        }
                    }
                    Expr::MethodCall { .. } => self.proven_method_effect(call, &mut walk),
                    Expr::New { type_name: Some(name), args } => {
                        let ty = self.expr_types.get(&call).copied()?;
                        let owner = crate::method_lookup::platform_type_key_id(self.db, ty)?;
                        let named = platform.get_type(name.as_str())?;
                        if platform.is_ambiguous_type_name(name.as_str())
                            || platform.get_type(&owner)? != named
                        {
                            return None;
                        }
                        let signature = self.bound_call_signature(call, &walk)?;
                        let CandidateId::Platform { method_id, .. } = signature.id else {
                            return None;
                        };
                        proven_signature_effect(
                            CallValueEffectTarget::Constructor(method_id),
                            signature,
                            args.len(),
                        )
                    }
                    _ => None,
                }?;
                Some((call, effect))
            })
            .collect()
    }

    fn bound_call_signature(&self, callee: ExprId, walk: &PathWalk) -> Option<&CallSignature> {
        let index = *walk.call_bindings.get(&callee)?;
        selected_signature(&self.call_arg_bindings[index].candidate)
    }

    fn proven_method_effect(&self, call: ExprId, walk: &mut PathWalk) -> Option<CallEffect> {
        if self.body.is_recovered(call) {
            return None;
        }
        match self.body.expr(call) {
            Expr::Call { callee, args } => {
                let callee = ExprId::from_idx(*callee);
                let Expr::Field { base, field } = self.body.expr(callee) else { return None };
                if self.body.is_recovered(callee) {
                    return None;
                }
                let signature = self.bound_call_signature(callee, walk)?;
                let target = self.method_effect_target(*base, field, walk)?;
                proven_signature_effect(target, signature, args.len())
            }
            Expr::MethodCall { receiver, method, args } => {
                let target = self.method_effect_target(*receiver, method, walk)?;
                let ty = self.expr_types.get(&ExprId::from_idx(*receiver)).copied()?;
                let info = crate::method_lookup::lookup_method(self.db, ty, method)?;
                let arg_types = args
                    .iter()
                    .map(|arg| {
                        self.expr_types
                            .get(&ExprId::from_idx(*arg))
                            .copied()
                            .unwrap_or_else(|| self.db.unknown())
                    })
                    .collect::<Vec<_>>();
                let binding =
                    crate::call_binding::resolve_binding(self.db, info.candidates, &arg_types);
                let signature = selected_signature(&binding.semantic)?;
                proven_signature_effect(target, signature, args.len())
            }
            _ => None,
        }
    }

    fn method_preserves_argument(
        &self,
        def: &dataflow::reaching_defs::Definition,
        defs: &dataflow::reaching_defs::ReachingDefsResult,
        walk: &mut PathWalk,
    ) -> bool {
        use dataflow::reaching_defs::{DefSite, WriteEventKind};

        let DefSite::MayWrite(id) = def.def_site else { return false };
        let Some(WriteEventKind::Argument { call, position, .. }) =
            defs.write(id).map(|write| write.kind)
        else {
            return false;
        };
        self.proven_method_effect(call, walk)
            .is_some_and(|effect| effect.preserved_arguments.contains(&(position as usize)))
    }

    fn method_effect_target(
        &self,
        receiver: ExprIdx,
        method: &Name,
        walk: &mut PathWalk,
    ) -> Option<CallValueEffectTarget> {
        let receiver = ExprId::from_idx(receiver);
        let ty = self.expr_types.get(&receiver).copied()?;
        let owner = crate::method_lookup::platform_type_key_id(self.db, ty)?;
        let platform = bsl_platform::PlatformData::instance();
        let target =
            CallValueEffectTarget::Method(platform.get_method(&owner, method.as_str())?.id);
        if platform.call_value_effects(target).is_empty()
            || platform.is_ambiguous_type_name(&owner)
            || hir_def::body::events::has_unresolved_jump(&self.body)
        {
            return None;
        }
        if walk.own_defs.is_none() {
            walk.own_defs = Some(self.flow.executable_reaching_defs(self.db)?);
        }
        match self.types_on_every_path(receiver, walk)?.as_slice() {
            [proved] if *proved == ty => Some(target),
            _ => None,
        }
    }

    fn any_call_name_shadowed(&mut self, names: &[Name]) -> bool {
        names.iter().any(|name| self.is_guard_call_shadowed(name))
    }

    fn is_guard_call_shadowed(&mut self, name: &Name) -> bool {
        self.is_call_name_shadowed(name)
            || self.global_surface_partly_unknown
            || self.implicit_self_surface_partly_unknown()
            || self.bare_receiver_shadows_global_call(name, 1)
    }

    /// Whether an unread owner or form surface prevents ruling out an implicit-receiver shadow
    /// on this module, while preserving positive platform-call narrowing in config-less buffers
    /// whose `ModuleType` is `Unknown`.
    fn implicit_self_surface_partly_unknown(&self) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::OrdinaryForm { owner, .. } => {
                self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1)
            }
            ImplicitSelfSurface::OrdinaryFormRead { .. } => true,
            ImplicitSelfSurface::Unreadable => self.get_resolver().module_id().is_some_and(|id| {
                self.db.module_metadata(id).module_type != bsl_metadata::ModuleType::Unknown
            }),
            _ => false,
        }
    }

    /// Whether `call` may mutate module-level `Перем` state: constructors and unshadowed pure
    /// guard built-ins (`ТипЗнч`, `Тип`, `ЗначениеЗаполнено`) cannot.
    fn call_may_mutate_module_state(&mut self, call: ExprId) -> bool {
        match self.body.expr(call) {
            Expr::New { .. } => false,
            Expr::Call { callee, .. } => {
                let callee_name = match self.body.expr_idx(*callee) {
                    Expr::Path(name) if crate::narrow::is_guard_builtin_name(name) => {
                        Some(name.clone())
                    }
                    _ => None,
                };
                match callee_name {
                    Some(name) => self.is_guard_call_shadowed(&name),
                    None => true,
                }
            }
            _ => true,
        }
    }

    fn is_call_name_shadowed(&mut self, name: &Name) -> bool {
        // Variables are NOT asked: BSL keeps names of variables and of methods
        // apart, so `Имя(...)` is looked up among methods even where a local
        // `Имя` exists. The BSP idiom `КаталогПрограммы = КаталогПрограммы();`
        // is exactly that, 17 times over on a real configuration — treating the
        // local as an owner would silence every one of them.
        // A module-level `Перем` is a variable too and is not asked either: a module
        // `Перем СтрДлина` leaves `СтрДлина("abcd")` calling the platform function
        // (checked on 8.3.17 and 8.3.27).
        let key = NormName::intern(name.as_str());
        if self.bare_module_method_exists(name) {
            return true;
        }
        let possible_env = self.possible_env;
        self.global_export_map().get(&key).is_some_and(|export| {
            export.variants.iter().any(|v| {
                self.db.interface_method(v.method).is_none_or(|decl| {
                    !decl.preproc_contradiction
                        && (possible_env.is_empty()
                            || (decl.preproc_env | decl.preproc_undecided).intersects(possible_env))
                })
            })
        })
    }

    fn record_notify_constructor_environment(
        &mut self,
        expr: ExprId,
        name: &str,
        available: hir_def::execution_env::EnvFlags,
    ) {
        if bsl_platform::PlatformDataInner::instance().is_notify_description_type_name(name) {
            self.notify_constructor_environments.entry(expr).or_insert(
                NotifyConstructorEnvironment {
                    definite: self.routed_env.map_or(self.body_env, |env| env.notify_definite),
                    possible: self.routed_env.map_or(self.possible_env, |env| env.notify_possible),
                    available,
                },
            );
        }
    }

    /// The same type-availability check as the syntactic `Новый X`, for a name
    /// that arrived as a string value (`Новый("X")`, `Новый(Тип("X"))`). A
    /// qualified name denotes a configuration object rather than a platform
    /// type, and configuration objects carry no per-environment availability.
    fn check_constructed_type_env(&mut self, expr: ExprId, name: &str) {
        if name.contains('.') {
            return;
        }
        let platform = bsl_platform::PlatformDataInner::instance();
        let Some(platform_type) = platform.get_type(name) else {
            return;
        };
        if platform.is_ambiguous_type_name(name) {
            return;
        }
        let environment =
            hir_def::execution_env::EnvFlags::from_platform_context(platform_type.context.as_ref());
        self.record_notify_constructor_environment(expr, name, environment);
        let type_name = Name::new(name);
        self.check_member_env(expr, &type_name, environment, EnvMemberKind::Type);
        self.check_min_platform(expr, &type_name, || crate::min_platform::constructed_type(name));
    }

    /// Accessibility of a cross-module call to `callee_module` (a common
    /// module): every environment this body runs in must either be one the
    /// callee is compiled for, or — for `ВызовСервера` modules — a client
    /// environment or the external connection making a remote server call.
    /// `module_name` is the name as written at the call site; `None` (a bare
    /// call to a global module's export) falls back to the module's metadata
    /// name.
    fn check_common_module_callee_env(
        &mut self,
        expr: ExprId,
        module_name: Option<&Name>,
        callee_module: hir_def::ModuleId,
    ) {
        use hir_def::execution_env::{self, EnvFlags};
        if self.body_env.is_empty() || callee_module.file_id == self.context_file_id {
            return;
        }
        // Physical flags per callee module are cached per body: a body calling
        // the same module many times must not record a salsa dependency per
        // call.
        let cached = match self.callee_module_env.get(&callee_module.file_id) {
            Some(v) => *v,
            None => {
                let opts = self.db.env_options_for_file(callee_module.file_id);
                let metadata = self.db.module_metadata(callee_module);
                let v = metadata
                    .common_module
                    .as_ref()
                    .map(|cm| (execution_env::common_module_env(cm, &opts), cm.is_server_call()));
                self.callee_module_env.insert(callee_module.file_id, v);
                v
            }
        };
        let Some((physical_env, physical_server_call)) = cached else { return };

        let missing_with = |env: EnvFlags, server_call: bool| {
            if env.is_empty() {
                return EnvFlags::EMPTY;
            }
            let mut missing = self.body_env.without(env) & self.checked_env;
            if server_call {
                missing = missing.without(EnvFlags::SERVER_CALL_CALLERS);
            }
            missing
        };

        // Fast path on the resolved body's physical flags. An extension that
        // NARROWS an adopted module's flags slips through here as a missed
        // diagnostic — accepted: adoption in practice widens access
        // (`ВызовСервера`, client contexts), and the trade keeps the
        // configuration-scoped lookup off the hot path entirely.
        if missing_with(physical_env, physical_server_call).is_empty() {
            return;
        }

        let metadata = self.db.module_metadata(callee_module);
        let Some(physical) = metadata.common_module.as_ref() else { return };
        let name = match module_name {
            Some(name) => name.clone(),
            None => Name::new(bsl_metadata::MdObject::name(physical.as_ref())),
        };
        // The caller's own extension may adopt the module and replace its
        // flags wholesale (enable `ВызовСервера` or client contexts), so
        // before reporting, re-judge against the flags visible TO THE CALLER.
        // The physical flags stand when the provider has no configuration
        // scoping.
        let opts = self.db.env_options_for_file(self.context_file_id);
        let caller_scoped = self.db.resolve_common_module(self.context_file_id, name.as_str());
        let cm = caller_scoped.as_deref().unwrap_or(physical);
        let missing =
            missing_with(execution_env::common_module_env(cm, &opts), cm.is_server_call());
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name,
            callee_kind: EnvCalleeKind::CommonModule,
            missing,
        });
    }

    /// Accessibility of a same-module call across compilation directives.
    /// In a form or command module a client-side caller invoking a server method
    /// is the form's regular remote server call, so only the server side is a
    /// violation there: code compiled for the server cannot reach a method that
    /// exists only on the client. An object-family module has no remote call
    /// (see [`hir_def::execution_env::local_server_call_is_remote`]).
    fn check_local_callee_envs(
        &mut self,
        expr: ExprId,
        name: &Name,
        callee_local_ids: &[hir_def::MethodKey],
    ) {
        use hir_def::execution_env::EnvFlags;
        if self.body_env.is_empty() || callee_local_ids.is_empty() {
            return;
        }
        let mut callee_env = EnvFlags::EMPTY;
        for &callee_local_id in callee_local_ids {
            let env = match self.local_callee_env.get(&callee_local_id) {
                Some(&env) => env,
                None => {
                    let opts = self.db.env_options_for_file(self.context_file_id);
                    let env = crate::method_environment::effective_method_env(
                        self.db,
                        hir_def::MethodId {
                            module: hir_def::ModuleId { file_id: self.context_file_id },
                            local_id: callee_local_id,
                        },
                        &opts,
                    );
                    self.local_callee_env.insert(callee_local_id, env);
                    env
                }
            };
            if env.is_empty() {
                return;
            }
            callee_env = callee_env | env;
        }
        if callee_env.is_empty() {
            return;
        }
        let mut missing = self.body_env.without(callee_env) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        let module_type = self
            .db
            .module_metadata(hir_def::ModuleId { file_id: self.context_file_id })
            .module_type;
        if hir_def::execution_env::local_server_call_is_remote(module_type) {
            missing = missing & EnvFlags::SERVER_SIDE;
        }
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name: name.clone(),
            callee_kind: EnvCalleeKind::LocalMethod,
            missing,
        });
    }

    fn check_external_object_callee_env(
        &mut self,
        expr: ExprId,
        name: &Name,
        method: hir_def::MethodId,
    ) {
        if self.body_env.is_empty() {
            return;
        }
        let options = self.db.env_options_for_file(method.module.file_id);
        let Some(environment) =
            crate::method_environment::possible_method_env(self.db, method, &options)
        else {
            return;
        };
        let missing = self.body_env.without(environment) & self.checked_env;
        if missing.is_empty() {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::ModuleAccessibility {
            expr,
            name: name.clone(),
            callee_kind: EnvCalleeKind::LocalMethod,
            missing,
        });
    }

    fn push_deprecated_platform_member_diagnostic(
        &mut self,
        expr: ExprId,
        receiver_ty: TypeId,
        member_name: &Name,
        is_property: bool,
    ) {
        let Some(type_name) = self.exact_platform_owner(receiver_ty) else {
            return;
        };

        let owner_key = type_name.as_str().fold_lower();
        if !DEPRECATED_PLATFORM_MEMBER_OWNERS.contains(owner_key.as_str()) {
            return;
        }

        let lookup = if is_property {
            Lookup::property(type_name.as_str(), member_name.as_str())
        } else {
            Lookup::method(type_name.as_str(), member_name.as_str())
        };
        if deprecation::registry().lookup(lookup).is_none() {
            return;
        }

        self.push_inference_diagnostic(InferenceDiagnostic::DeprecatedPlatformMember {
            expr,
            type_name,
            member_name: member_name.clone(),
            is_property,
        });
    }

    fn text_environments(&self) -> Option<ModeMasks> {
        if let Some(env) = self.routed_env {
            return env.configured;
        }
        let env = self.possible_env;
        if env.is_empty() {
            return None;
        }
        if let DefWithBodyId::Method(local_id) = self.owner {
            let module = hir_def::ModuleId::new(self.context_file_id);
            if let Some(decl) = self.db.interface_method(hir_def::MethodId { module, local_id }) {
                return Some(decl.preproc_modes.possible.map(|mask| mask & env));
            }
        }
        Some([env; 2])
    }

    pub fn finish(mut self) -> BodyInferenceResult {
        let notify_receiver_resolutions = self.finish_notify_receiver_resolutions();
        let notify_receiver_indeterminate = self.finish_notify_receiver_indeterminate();
        let query_facts_incomplete = self.query_facts_deferred;
        let reaching_defs_incomplete = self.reaching_defs_skipped.get();
        let reaching_defs_work_spent = self.reaching_defs_work_spent.get();
        let query_facts =
            if query_facts_incomplete { Default::default() } else { self.query_facts() };
        let local_writes = self.local_writes();
        let open_result = self.returns_open_value();
        if self.global_exports.is_none()
            && self
                .call_arg_bindings
                .iter()
                .any(|b| matches!(self.body.expr(b.call_expr), Expr::Path(_)))
        {
            self.global_export_map();
        }
        // Keep only shadow candidates for calls made by this body, not the
        // entire workspace's omitted headers in every inference result.
        if !self.torn_exports.is_empty() {
            let calls: FxHashSet<_> = self
                .call_arg_bindings
                .iter()
                .filter_map(|binding| {
                    let Expr::Path(name) = self.body.expr(binding.call_expr) else { return None };
                    Some(NormName::intern(name.as_str()))
                })
                .collect();
            self.torn_exports.retain(|name| calls.contains(name));
        }
        BodyInferenceResult {
            owner: self.owner,
            text_flow: TextFlow {
                local_writes,
                environments: self.text_environments(),
                context_file: Some(self.context_file_id),
                paired_base: self.paired_base(),
                proceed_base: self.proceed_base,
                torn_exports: self.torn_exports.into_boxed_slice(),
            },
            // `var_types` is `NormName`-keyed internally (the hot lookup path during
            // inference); the public result stays `String`-keyed for its many
            // consumers across crate boundaries, so materialise once here — a
            // single allocation per body, replacing a fold per lookup.
            var_types: self.var_types.iter().map(|(k, v)| (k.as_str().to_string(), *v)).collect(),
            implicit_locals: self.implicit_locals,
            binding_types: self.binding_types,
            expr_types: self.expr_types,
            notify_constructor_environments: self.notify_constructor_environments,
            notify_receiver_resolutions,
            notify_receiver_indeterminate,
            assignment_target_resolutions: self.assignment_target_resolutions,
            rejected_assignment_targets: self.rejected_assignment_targets,
            diagnostics: self.diagnostics,
            call_arg_bindings: self.call_arg_bindings,
            uncompiled_stmts: self.uncompiled_stmts,
            dead_stmts: self.dead_stmts,
            owner_is_dead: self.owner_is_dead,
            query_facts,
            query_facts_incomplete,
            reaching_defs_incomplete,
            reaching_defs_work_spent,
            return_expr_ids: self.return_expr_ids,
            open_result,
        }
    }

    /// Defer query facts to a reader that owns the reaching-definitions budget.
    /// The finished result marks them incomplete, so no consumer may read the
    /// empty answer as a complete one.
    fn defer_query_facts(&mut self) {
        self.query_facts_deferred = true;
    }

    /// Bound inference's reaching-definitions solves by the projection's shared
    /// allowance; the finished result records the work used and whether a solve stopped.
    fn defer_reaching_definitions_with_limit(&mut self, work_limit: usize) {
        self.reaching_defs_deferred = true;
        self.reaching_defs_work_remaining.set(work_limit);
    }

    fn account_reaching_defs_work(&mut self, spent: usize, incomplete: bool) {
        self.reaching_defs_work_spent
            .set(self.reaching_defs_work_spent.get().saturating_add(spent));
        if incomplete {
            self.reaching_defs_skipped.set(true);
        }
    }

    fn executable_reaching_defs(&self) -> Option<Arc<dataflow::reaching_defs::ReachingDefsResult>> {
        if !self.reaching_defs_deferred {
            return self.flow.executable_reaching_defs(self.db);
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.executable_reaching_defs_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    fn reaching_defs(&self) -> Option<Arc<dataflow::reaching_defs::ReachingDefsResult>> {
        if !self.reaching_defs_deferred {
            // The spliced body's IDs belong to neither physical file's memoised
            // flow, so an effective module solves over its own detached flow.
            if self.local_symbols.is_some() {
                return self.flow.reaching_defs(self.db);
            }
            let module = hir_def::ModuleId::new(self.context_file_id);
            return match self.owner {
                DefWithBodyId::Method(local_id) => self.db.method_reaching_definitions(
                    MethodIdInput::new(self.db, hir_def::MethodId { module, local_id }),
                ),
                DefWithBodyId::ModuleCode => {
                    self.db.module_code_reaching_definitions(self.context_file_id)
                }
            };
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.reaching_defs_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    fn flow_cfg(&self) -> Option<Arc<cfg::ControlFlowGraph>> {
        if !self.reaching_defs_deferred {
            return Some(self.flow.cfg(self.db));
        }

        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let result = self.flow.cfg_with_work(self.db, &mut |work| {
            let accepted = charge_deferred_reaching_defs(
                &self.reaching_defs_work_remaining,
                &self.reaching_defs_work_spent,
                &self.reaching_defs_since_cancel,
                work,
                &mut cancel,
            );
            if !accepted {
                self.reaching_defs_skipped.set(true);
            }
            accepted
        });
        if result.is_none() {
            self.reaching_defs_skipped.set(true);
        }
        result
    }

    fn finish_notify_receiver_indeterminate(&self) -> FxHashSet<ExprId> {
        self.indeterminate_bare_reads.clone()
    }

    fn finish_notify_receiver_resolutions(&self) -> FxHashMap<ExprId, (BareNameOrigin, TypeId)> {
        self.bare_name_resolutions.clone()
    }

    /// The query executions of the finished body. Judged only now: a local's type at a
    /// call is read off the definitions that reach it, some of which the walk meets later.
    fn query_facts(&mut self) -> crate::query_in_loop::BodyQueryFacts {
        let bindings: FxHashMap<ExprId, usize> = self
            .call_arg_bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| (binding.call_expr, index))
            .collect();
        let module = self
            .local_symbols
            .as_ref()
            .map_or(hir_def::ModuleId::new(self.context_file_id), |symbols| symbols.module_id());
        let mut facts = crate::query_in_loop::BodyQueryFacts::default();
        let mut cache = QueryFactsCache::default();
        for idx in 0..self.query_call_sites.len() {
            let (call, in_loop_body) = self.query_call_sites[idx];
            if self.body.is_recovered(call) {
                continue;
            }
            let through_rebinding = self.query_execution_kind(call, &bindings, true, &mut cache);
            if let Some(kind) = through_rebinding
                .or_else(|| self.query_execution_kind(call, &bindings, false, &mut cache))
            {
                facts.executions.push(crate::query_in_loop::QueryExecutionSite {
                    call,
                    kind,
                    in_loop_body,
                    proved_through_rebinding: through_rebinding.is_some(),
                });
            } else if let Some(target) =
                self.called_user_method(call, &bindings, module, &mut cache)
            {
                let unreachable = cache.has_exits(self)
                    && !cache.has_unresolved_jump(self)
                    && self
                        .executable_reaching_defs()
                        .is_some_and(|defs| defs.proves_unreachable(call));
                if !unreachable {
                    facts.local_calls.push(crate::query_in_loop::LocalQueryCall {
                        call,
                        target,
                        in_loop_body,
                    });
                }
            }
        }
        facts
    }

    /// The local user method of `module` a call resolved to, verified against the reaching
    /// receiver types when the callee is a field call on a written local.
    fn called_user_method(
        &mut self,
        call: ExprId,
        bindings: &FxHashMap<ExprId, usize>,
        module: hir_def::ModuleId,
        cache: &mut QueryFactsCache,
    ) -> Option<hir_def::MethodId> {
        let Expr::Call { callee, .. } = self.body.expr(call) else { return None };
        let callee = ExprId::from_idx(*callee);
        let binding = &self.call_arg_bindings[*bindings.get(&callee)?];
        let target =
            crate::query_in_loop::selected_user_method(&binding.candidate.resolution.selection)?;
        if target.module != module {
            return None;
        }
        let base_id = match self.body.expr(callee) {
            Expr::Field { base, .. } => Some(ExprId::from_idx(*base)),
            _ => None,
        };
        if let Some(base_id) = base_id {
            if self.receiver_depends_on_written_local(base_id) {
                if cache.has_unresolved_jump(self) {
                    return None;
                }
                let own_defs = self.executable_reaching_defs()?;
                let walked = self.expr_types.get(&base_id).copied()?;
                self.global_export_map();
                let mut walk = PathWalk {
                    inferred_leaves: true,
                    own_defs: Some(own_defs),
                    weigh_possible_writes: true,
                    reject_shared_vars: true,
                    ..PathWalk::default()
                };
                let reaching = self.types_on_every_path(base_id, &mut walk)?;
                let walked_reaches = reaching.iter().any(|ty| {
                    *ty == walked
                        || !crate::query_in_loop::all_leaf_types(self.db, *ty, &mut |leaf| {
                            leaf != walked
                        })
                });
                if !walked_reaches {
                    return None;
                }
            }
        }
        Some(target)
    }

    /// Whether `expr` starts from a local name written in this body (walking through field, index
    /// and method/field-call receiver chains, matching `types_on_every_path`).
    fn receiver_depends_on_written_local(&self, mut expr: ExprId) -> bool {
        loop {
            if self.checked_receivers.contains_key(&expr) {
                return false;
            }
            match self.body.expr(expr) {
                Expr::Path(name) => return self.body_writes_name(name),
                Expr::Field { base, .. } | Expr::Index { base, .. } => {
                    expr = ExprId::from_idx(*base);
                }
                Expr::MethodCall { receiver, .. } => expr = ExprId::from_idx(*receiver),
                Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                    Expr::Field { base, .. } => expr = ExprId::from_idx(*base),
                    _ => return false,
                },
                _ => return false,
            }
        }
    }

    /// The operation a call proves to execute. Reaching definitions are solved on the first call
    /// that names one, as most bodies have none. They are those of the body at hand, which in
    /// an effective module is not the one the module's memoised definitions number, and
    /// without what only dead code carries: such a value is not one a call can see.
    /// `weigh_possible_writes` decides whether a call or `Выполнить` that may rebind the
    /// receiver first leaves it unproved.
    fn query_execution_kind(
        &mut self,
        call: ExprId,
        bindings: &FxHashMap<ExprId, usize>,
        weigh_possible_writes: bool,
        cache: &mut QueryFactsCache,
    ) -> Option<crate::query_in_loop::QueryExecutionKind> {
        use crate::query_in_loop::{
            all_leaf_types, resolves_to_platform_method, selected_platform_method,
            QueryExecutionKind,
        };

        let (receiver, kind, binding_idx) = match self.body.expr(call) {
            Expr::Call { callee, .. } => {
                let callee = ExprId::from_idx(*callee);
                let Expr::Field { base, field } = self.body.expr(callee) else { return None };
                if self.body.is_recovered(callee) {
                    return None;
                }
                // Bound to the callee, so a nested call in an argument cannot answer for it.
                (
                    ExprId::from_idx(*base),
                    QueryExecutionKind::of_method(field)?,
                    bindings.get(&callee).copied(),
                )
            }
            Expr::MethodCall { receiver, method, .. } => {
                (ExprId::from_idx(*receiver), QueryExecutionKind::of_method(method)?, None)
            }
            _ => return None,
        };
        // Unlike `Query.Execute`, register read names (`Получить`, `Выбрать`, ...) are ordinary
        // methods on collections and query selections too, so a receiver that may have been
        // rebound by a call or `Выполнить` cannot prove a register read even for callers.
        if kind == QueryExecutionKind::RegisterRead && !weigh_possible_writes {
            return None;
        }
        // Collections and query results have `Получить` and `Выбрать` too: skip the reaching-defs
        // solve when the receiver cannot hold a register manager on any path.
        if kind == QueryExecutionKind::RegisterRead {
            let may_be_register = if let Some(checked) = self.checked_receivers.get(&receiver) {
                kind.proved_by(self.db, *checked)
            } else if let Expr::Path(name) = self.body.expr(receiver) {
                if self.body_writes_name(name) {
                    cache.possible_register_vars(self).contains(&NormName::intern(name.as_str()))
                } else {
                    self.expr_types.get(&receiver).is_some_and(|ty| kind.proved_by(self.db, *ty))
                }
            } else {
                self.expr_types.get(&receiver).is_some_and(|ty| kind.proved_by(self.db, *ty))
            };
            if !may_be_register {
                return None;
            }
        }

        // The executable definitions are solved over a body with a syntax error too, but a jump
        // to a label the body lacks leaves the paths themselves unknown.
        if cache.has_unresolved_jump(self) {
            return None;
        }
        let own_defs = self.executable_reaching_defs()?;
        if own_defs.proves_unreachable(call) {
            return None;
        }
        if kind == QueryExecutionKind::RegisterRead {
            self.global_export_map();
        }
        let mut walk = PathWalk {
            inferred_leaves: true,
            own_defs: Some(own_defs),
            weigh_possible_writes,
            reject_shared_vars: kind == QueryExecutionKind::RegisterRead,
            ..PathWalk::default()
        };
        let receiver_types = self.types_on_every_path(receiver, &mut walk)?;
        if receiver_types.is_empty()
            || !receiver_types.iter().all(|ty| kind.proved_by(self.db, *ty))
        {
            return None;
        }
        // Only reuse the forward walk's binding when it was resolved on the exact single
        // non-union type proved to reach this call; otherwise check every reaching leaf type
        // (including manager-module user overrides and unread bodies for register reads).
        let binding_matches_receiver = binding_idx.is_some()
            && !self.checked_receivers.contains_key(&receiver)
            && receiver_types.len() == 1
            && self.expr_types.get(&receiver) == Some(&receiver_types[0])
            && !matches!(self.db.lookup_type(receiver_types[0]), TypeKind::Union(_));
        if binding_matches_receiver {
            let binding = &self.call_arg_bindings[binding_idx.unwrap()];
            if self.calls_with_unread_target.contains(&binding.call_expr)
                || !selected_platform_method(&binding.candidate.resolution.selection)
            {
                return None;
            }
        } else {
            let (method, args) = match self.body.expr(call) {
                Expr::Call { callee, args } => {
                    let Expr::Field { field, .. } = self.body.expr_idx(*callee) else {
                        return None;
                    };
                    (field, args)
                }
                Expr::MethodCall { method, args, .. } => (method, args),
                _ => return None,
            };
            let argument_types = args
                .iter()
                .map(|arg| {
                    self.expr_types
                        .get(&ExprId::from_idx(*arg))
                        .copied()
                        .unwrap_or_else(|| self.db.unknown())
                })
                .collect::<Vec<_>>();
            let resolver = (kind == QueryExecutionKind::RegisterRead).then(|| self.get_resolver());
            let mut resolves_leaf = |leaf: TypeId| {
                if let Some(resolver) = resolver.as_ref() {
                    if !matches!(
                        crate::method_resolution::resolve_user_call(
                            self.db, leaf, method, resolver
                        ),
                        crate::method_resolution::UserCallTarget::NotUserMethod
                    ) {
                        return false;
                    }
                }
                resolves_to_platform_method(self.db, leaf, method, &argument_types)
            };
            if !receiver_types.iter().all(|ty| all_leaf_types(self.db, *ty, &mut resolves_leaf)) {
                return None;
            }
        }
        Some(kind)
    }

    /// Local names that can hold a register manager on some path: directly seeded by a
    /// register-manager type and propagated across `dst = src` / `Для Каждого dst Из src` copies.
    fn build_possible_register_vars(&self) -> FxHashSet<NormName> {
        use std::collections::VecDeque;

        use crate::query_in_loop::may_yield_register_manager;

        let mut possible = FxHashSet::default();
        let mut copy_edges: FxHashMap<NormName, Vec<NormName>> = FxHashMap::default();
        for (id, binding) in self.body.bindings_iter() {
            if self
                .binding_types
                .get(&id)
                .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
            {
                possible.insert(NormName::intern(binding.name.as_str()));
            }
        }
        for (_, stmt) in self.body.stmts_iter() {
            match stmt {
                Stmt::Assign { target, value } => {
                    if let Expr::Path(written) = self.body.expr_idx(*target) {
                        let dst = NormName::intern(written.as_str());
                        let value_id = ExprId::from_idx(*value);
                        if self
                            .expr_types
                            .get(&value_id)
                            .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
                        {
                            possible.insert(dst);
                        } else if let Expr::Path(src) = self.body.expr(value_id) {
                            copy_edges.entry(NormName::intern(src.as_str())).or_default().push(dst);
                        }
                    }
                }
                Stmt::ForEach { var, collection, .. } => {
                    let dst = NormName::intern(self.body.binding_idx(*var).name.as_str());
                    let coll_id = ExprId::from_idx(*collection);
                    if self
                        .expr_types
                        .get(&coll_id)
                        .is_some_and(|ty| may_yield_register_manager(self.db, *ty))
                    {
                        possible.insert(dst);
                    } else if let Expr::Path(src) = self.body.expr(coll_id) {
                        copy_edges.entry(NormName::intern(src.as_str())).or_default().push(dst);
                    }
                }
                _ => {}
            }
        }
        for (&expr, &ty) in &self.checked_receivers {
            if let Expr::Path(name) = self.body.expr(expr) {
                if may_yield_register_manager(self.db, ty) {
                    possible.insert(NormName::intern(name.as_str()));
                }
            }
        }
        if possible.is_empty() {
            return possible;
        }
        let mut queue: VecDeque<NormName> = possible.iter().copied().collect();
        while let Some(src) = queue.pop_front() {
            if let Some(dsts) = copy_edges.get(&src) {
                for &dst in dsts {
                    if possible.insert(dst) {
                        queue.push_back(dst);
                    }
                }
            }
        }
        possible
    }

    fn record_candidate_call_arg_binding(
        &mut self,
        call_expr: ExprId,
        args: &[ExprId],
        mut candidates: crate::call_resolution::CallCandidateSet,
    ) -> TypeId {
        let min_platform = self.effective_min_platform();
        if let Some(minimum) = min_platform {
            candidates.lower_to_platform(minimum);
        }
        let argument_types = args
            .iter()
            .map(|arg| self.expr_types.get(arg).copied().unwrap_or_else(|| self.db.unknown()))
            .collect::<Vec<_>>();
        let projection = crate::call_binding::resolve_binding(self.db, candidates, &argument_types);
        let return_ty = projection.semantic.resolution.return_ty;
        if !self.body.is_recovered(call_expr) {
            self.call_arg_bindings.push(CallArgBinding {
                owner: self.owner,
                call_expr,
                args: args.to_vec(),
                candidate: projection.semantic,
                in_dead_branch: self.in_dead_branch,
                min_platform,
            });
        }
        return_ty
    }

    /// Narrows the declared return of a first-argument-typed builtin (see
    /// [`builtin::returns_first_argument_type`]) to that argument's type. A first argument
    /// inside the comparable family narrows; a foreign one says nothing about which variant
    /// runs, so the declared union stays. An unknown one leaves the result unknown: the
    /// declared union would claim `Строка` for `Макс(Параметр, 1)` and accuse the next
    /// number-only consumer (`Формат(..., "ЧГ=0")`) on the strength of nothing.
    /// The rule is the platform function's: a module method or a global export that owns
    /// the name answers for its own result. A same-named variable does not take the name
    /// over (see [`Self::is_call_name_shadowed`]), so the narrowing stays there.
    fn refine_first_argument_return(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        declared: TypeId,
    ) -> TypeId {
        if !builtin::returns_first_argument_type(name.as_str())
            || self.bare_module_method_exists(name)
            || self.is_call_name_shadowed(name)
        {
            return declared;
        }
        let Some(first) = args.first().and_then(|arg| self.expr_types.get(arg)).copied() else {
            return declared;
        };
        if self.is_unknown(first) {
            return first;
        }
        let comparable = |ty: TypeId| {
            matches!(
                self.db.lookup_type(ty),
                TypeKind::Number(_) | TypeKind::String(_) | TypeKind::Date(_) | TypeKind::Boolean
            )
        };
        let narrows = match self.db.lookup_type(first) {
            TypeKind::Union(arms) => arms.iter().all(|arm| comparable(*arm)),
            _ => comparable(first),
        };
        if narrows {
            first
        } else {
            declared
        }
    }

    /// An `&ИзменениеИКонтроль` splice is inferred against the base form. An item
    /// the extension's own `Form.xml` adds is not a miss on that form.
    fn extension_form_lists_item(&self, field: &hir_def::Name) -> bool {
        let Some(extension) = self.effective_extension else { return false };
        self.db
            .module_metadata(extension)
            .form
            .as_ref()
            .is_some_and(|form| form.find_element(field.as_str()).is_some())
    }

    fn get_resolver(&self) -> Resolver {
        let module_id = hir_def::ModuleId { file_id: self.context_file_id };
        match &self.local_symbols {
            Some(symbols) => Resolver::with_builtins_and_workspace_effective(
                module_id,
                Arc::clone(symbols),
                self.effective_extension,
            ),
            None => match self.weaving_base {
                Some(base) => Resolver::with_builtins_and_workspace_weaving(module_id, base),
                None => Resolver::with_builtins_and_workspace(module_id),
            },
        }
    }

    fn body_declares_binding(&self, name: &hir_def::Name) -> bool {
        let target = NormName::intern(name.as_str());
        self.body
            .bindings_iter()
            .any(|(_, binding)| NormName::intern(binding.name.as_str()) == target)
    }

    fn enclosing_stmt_of(&self, expr: ExprId) -> Option<StmtId> {
        let index = self.expr_enclosing_stmt.get_or_init(|| self.body.build_enclosing_stmt_index());
        index.get(expr.into_raw().into_u32() as usize).copied().flatten()
    }

    fn compile_scope_at_expr(&self, expr: ExprId) -> CompileEnvScope {
        self.enclosing_stmt_of(expr)
            .and_then(|stmt| self.body_stmt_scopes.get(&stmt).copied())
            .unwrap_or_else(CompileEnvScope::unknown)
    }

    fn body_binding_applies_at_scope(&self, target: NormName, read_scope: CompileEnvScope) -> bool {
        if self.param_names.contains(&target) {
            return true;
        }
        self.body_binding_scopes.get(&target).is_some_and(|scopes| {
            scopes.iter().any(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        })
    }

    fn body_binding_applies_at(&self, name: &Name, expr: ExprId) -> bool {
        let target = NormName::intern(name.as_str());
        if self.param_names.contains(&target) {
            return true;
        }
        let read_scope = self.compile_scope_at_expr(expr);
        self.body_binding_applies_at_scope(target, read_scope)
    }

    fn body_assignment_overlaps_at_scope(
        &self,
        target: NormName,
        read_scope: CompileEnvScope,
    ) -> bool {
        self.body_assignment_scopes.get(&target).is_some_and(|scopes| {
            scopes.iter().any(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        })
    }

    fn body_local_assignment_applies_at(&mut self, name: &Name, expr: ExprId) -> bool {
        let target = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(expr);
        self.body_assignment_overlaps_at_scope(target, read_scope)
            && (is_self_name(&name.as_str().fold_lower())
                || self.assignment_can_declare_implicit_local_with_binding(
                    name,
                    self.body_binding_applies_at_scope(target, read_scope),
                ))
    }

    /// Whether a body binding or assignment owns this bare name at this read.
    /// Both value reads and method-call receivers use this verdict so a later
    /// assignment in a disjoint compile environment cannot shadow a global only
    /// for one inference path.
    fn body_owns_bare_name_at(
        &mut self,
        name: &Name,
        expr: ExprId,
        usage: BareNameUse,
    ) -> BodyNameOwnership {
        let resolver = self.get_resolver();
        let name_lower = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(expr);
        let body_binding_shadows = self.body_binding_applies_at_scope(flow_key, read_scope);
        let scope_sensitive = self.body_assignment_scopes.get(&flow_key).is_some_and(|scopes| {
            scopes.iter().any(|opt| !opt.is_some_and(|scope| scope.may_overlap(read_scope)))
        });
        let local_assignment_applies = self.body_assignment_overlaps_at_scope(flow_key, read_scope)
            && (is_self_name(&name_lower)
                || self.assignment_can_declare_implicit_local_with_binding(
                    name,
                    body_binding_shadows,
                ));
        let bodywide_local = local_assignment_applies
            && (is_self_name(&name_lower) || resolver.user_common_module_exists(self.db, name));
        let mut body_local_assignment_shadows = bodywide_local
            || (self.assigned_var_names.contains(&flow_key) && local_assignment_applies);
        if scope_sensitive
            && usage == BareNameUse::ReadValue
            && body_local_assignment_shadows
            && !bodywide_local
        {
            body_local_assignment_shadows = self.implicit_local_reaches(expr, name);
        }
        let assigned_in_body = body_binding_shadows || body_local_assignment_shadows;

        BodyNameOwnership {
            body_binding_shadows,
            scope_sensitive,
            assigned_in_body,
            bodywide_local,
        }
    }

    /// Whether assignment syntax for `name` may introduce an implicit local.
    /// Mirrors the exclusions in assignment inference so reaching definitions
    /// cannot turn a rejected write to a module/global property into a local.
    fn assignment_can_declare_implicit_local(&mut self, name: &Name) -> bool {
        let body_binding = self.body_declares_binding(name);
        self.assignment_can_declare_implicit_local_with_binding(name, body_binding)
    }

    fn assignment_can_declare_implicit_local_at(&mut self, name: &Name, expr: ExprId) -> bool {
        let body_binding = self.body_binding_applies_at(name, expr);
        self.assignment_can_declare_implicit_local_with_binding(name, body_binding)
    }

    fn assignment_can_declare_implicit_local_with_binding(
        &mut self,
        name: &Name,
        body_binding: bool,
    ) -> bool {
        use hir_def::resolver::Resolution;

        let resolver = self.get_resolver();
        let resolved = resolver.resolve_name(self.db, name);
        if matches!(resolved, Some(Resolution::Variable(_))) {
            return false;
        }
        let declared_owner =
            matches!(resolved, Some(Resolution::Method(_) | Resolution::Variable(_)))
                || body_binding;
        if !declared_owner
            && !self.in_method_without_form_context()
            && crate::form_self::resolve_form_self_property(self.db, &resolver, name).is_some()
        {
            return false;
        }
        let is_manager_collection = bsl_metadata::MdoType::from_plural(name.as_str())
            .is_some_and(|mdo| mdo.manager_type_prefix().is_some());
        !is_manager_collection || self.manager_collection_shadowed(name)
    }

    fn flow_local_type_at(&mut self, name: &Name, expr: ExprId) -> TypeId {
        let read_scope = self.compile_scope_at_expr(expr);
        let Some(definitions) = self.reaching_assignment_types(expr, name.as_str()) else {
            let target = NormName::intern(name.as_str());
            if let Some(ty) = self.body.params().find_map(|binding| {
                (NormName::intern(self.body.binding(binding).name.as_str()) == target)
                    .then(|| self.binding_types.get(&binding).copied())
                    .flatten()
            }) {
                return ty;
            }
            if let Some(ty) = self.body.bindings_iter().find_map(|(binding, local)| {
                (NormName::intern(local.name.as_str()) == target)
                    .then(|| {
                        let stmt = self.body_binding_scope_stmts.get(&binding)?;
                        self.body_stmt_scopes
                            .get(stmt)
                            .filter(|scope| scope.may_overlap(read_scope))?;
                        self.binding_types.get(&binding).copied()
                    })
                    .flatten()
            }) {
                return ty;
            }
            let assignments_are_compatible =
                self.body_assignment_scopes.get(&target).is_some_and(|scopes| {
                    !scopes.is_empty()
                        && scopes
                            .iter()
                            .all(|opt| opt.is_some_and(|scope| scope.may_overlap(read_scope)))
                });
            return if assignments_are_compatible {
                self.var_types.get(&target).copied().unwrap_or_else(|| self.db.unknown())
            } else {
                self.db.unknown()
            };
        };
        let mut types = Vec::new();
        for definition in definitions {
            if definition.possible_write {
                types.push(self.db.unknown());
                continue;
            }
            if let Some(stmt) = definition.stmt {
                let Some(scope) = self.body_stmt_scopes.get(&stmt).copied() else {
                    continue;
                };
                if !scope.may_overlap(read_scope) {
                    continue;
                }
            }
            if let Some(binding) = definition.binding {
                match self.body_binding_scope_stmts.get(&binding) {
                    Some(stmt) => {
                        let Some(scope) = self.body_stmt_scopes.get(stmt).copied() else {
                            continue;
                        };
                        if !scope.may_overlap(read_scope) {
                            continue;
                        }
                    }
                    None if self.body.params().any(|param| param == binding) => {}
                    None => continue,
                }
            }
            types.push(definition.ty.unwrap_or_else(|| self.db.unknown()));
        }
        if types.is_empty() {
            self.db.unknown()
        } else {
            self.db.union(types)
        }
    }

    fn refine_flow_local_type(&mut self, name: &Name, expr: ExprId, ty: TypeId) -> TypeId {
        if matches!(self.db.lookup_type(ty), TypeKind::Structure(_)) {
            let key = name.as_str().fold_lower();
            if let Some(rich) =
                crate::structure_keys::materialize(self.db, &self.structure_shapes, &key)
            {
                return rich;
            }
        }
        if crate::method_lookup::receiver_needs_refinement_id(self.db, ty) {
            if let Some(projections) = crate::query_text_dataflow::refine_query_at_use_site(
                self.db,
                self.context_file_id,
                self.owner,
                expr,
                name,
                &self.body,
            ) {
                return self.db.query(projections.iter().cloned().collect());
            }
        }
        ty
    }

    fn paired_base(&self) -> Option<hir_def::ModuleId> {
        self.weaving_base.or_else(|| self.local_symbols.as_ref().map(|symbols| symbols.module_id()))
    }

    /// Flow typing an assignment does not establish ownership: another body
    /// can change an export, and two reference parameters may alias. Use the
    /// declaration visible at each write, not all bindings retained by lowering.
    fn local_writes(&mut self) -> FxHashSet<ExprId> {
        let mut writes = FxHashSet::default();
        if self.body_assignment_stmts.is_empty() {
            return writes;
        }
        let resolver = self.get_resolver();
        let method = matches!(self.owner, DefWithBodyId::Method(_));
        // Splices and interceptors get the form context from their target,
        // even when a differently named extension method supplies the code.
        let physical_without_form = self.in_method_without_form_context();
        let without_form = self.routed_env.map_or(physical_without_form, |env| env.without_form)
            && self.db.module_metadata(hir_def::ModuleId::new(self.context_file_id)).module_type
                == bsl_metadata::ModuleType::FormModule;
        // A managed form's platform fields are open because the configuration
        // adds attributes. A loaded form lets us check those attributes and
        // the platform properties before using a recorded implicit assignment.
        let managed_form = crate::this_object::is_managed_form_module(self.db, &resolver);
        // A common form has no metadata owner through which the extension
        // could inherit its base attributes. Check both surfaces directly.
        let base_form = self
            .paired_base()
            .filter(|_| managed_form && !without_form)
            .map(|base| self.db.module_metadata(base));
        if without_form || !self.implicit_locals.is_empty() {
            self.global_export_map();
        }
        // Distinct identifiers may lowercase to the same whole string. The
        // assignment targets, unlike the first spelling in a bucket, survive.
        let implicit_targets: FxHashSet<_> = self
            .implicit_locals
            .values()
            .flat_map(|info| info.assignments.iter().map(|assignment| assignment.target))
            .collect();
        let top_level: FxHashSet<_> = self
            .body
            .body_stmts()
            .filter(|&id| matches!(self.body.stmt(id), Stmt::VarDecl { .. }))
            .collect();
        for (&key, stmts) in &self.body_assignment_stmts {
            let param = self.param_names.contains(&key).then(|| {
                self.body
                    .params()
                    .map(|id| self.body.binding(id))
                    .any(|b| b.is_val && NormName::intern(b.name.as_str()) == key)
            });
            // A loop variable is a reaching definition, not a declaration
            // of storage. A module-level VarDecl is never private to a body.
            let bindings = self.body_binding_stmts.get(&key);
            let declared = bindings.is_some_and(|ids| ids.iter().any(|id| top_level.contains(id)));
            let name = Name::new(key.as_str());
            // A partially applicable binding can itself cause FlowLocal.
            // Check the receiver independently where a declaration may be absent.
            let masked_member = !declared
                && (bindings.is_some() || (self.routed_env.is_some() && physical_without_form))
                && !without_form
                && self.implicit_self_surface_has_bare_fields()
                && ((!managed_form
                    && self.implicit_self_surface_is_missing(MemberSurface::Fields))
                    || crate::this_object_attr::standard_member_presence_unknown(
                        self.db, &resolver, &name,
                    )
                    || crate::this_object_attr::resolve_this_object_member(
                        self.db, &resolver, &name,
                    )
                    .is_some()
                    || crate::this_object_attr::resolve_this_record_set_member(
                        self.db, &resolver, &name,
                    )
                    .is_some()
                    || crate::form_self::ordinary_form_surface_owns_name(
                        self.db, &resolver, &name,
                    )
                    || crate::form_self::resolve_form_self_property(self.db, &resolver, &name)
                        .is_some()
                    || crate::form_attr::resolve_form_attribute(self.db, &resolver, &name)
                        .is_some());
            let implicit = !masked_member
                && base_form.as_ref().is_none_or(|base| {
                    base.form
                        .as_ref()
                        .is_some_and(|form| form.find_attribute(name.as_str()).is_none())
                })
                && resolver.resolve_module_variable(self.db, &name).is_none();
            let export = self.global_read_exports.as_ref().and_then(|exports| exports.get(&key));
            for &stmt in stmts {
                let Some(scope) = self.body_stmt_scopes.get(&stmt) else { continue };
                let visible_export = export.is_some_and(|e| {
                    scope.possible.is_none_or(|env| e.availability.intersects(env))
                });
                let Stmt::Assign { target, .. } = self.body.stmt(stmt) else { continue };
                let target = ExprId::from_idx(*target);
                let local = match self.assignment_target_resolutions.get(&target) {
                    Some(BareNameResolution::Resolved {
                        origin: BareNameOrigin::FlowLocal,
                        ..
                    })
                    | Some(BareNameResolution::Absent) => true,
                    // A builtin occupies the call namespace, not a variable
                    // slot. Resolution stops there before looking at the form.
                    Some(BareNameResolution::Resolved {
                        origin: BareNameOrigin::Builtin, ..
                    }) => {
                        without_form
                            || (managed_form
                                && crate::form_self::resolve_form_self_property(
                                    self.db, &resolver, &name,
                                )
                                .is_none()
                                && crate::form_attr::resolve_form_attribute(
                                    self.db, &resolver, &name,
                                )
                                .is_none())
                    }
                    Some(BareNameResolution::Indeterminate { gaps }) => {
                        (without_form || managed_form)
                            && gaps.as_slice() == [BareNameGap::MissingImplicitReceiverSurface]
                    }
                    _ => false,
                };
                // A form property may have prevented implicit-local registration
                // in the physical extension, but cannot own a contextless write.
                let displaced_member = without_form
                    && matches!(
                        self.assignment_target_resolutions.get(&target),
                        Some(BareNameResolution::Resolved {
                            origin: BareNameOrigin::FormMember,
                            ..
                        })
                    );
                let owned_implicitly = implicit
                    && !visible_export
                    && (displaced_member || (local && implicit_targets.contains(&target)));
                if param.unwrap_or(if declared { method } else { owned_implicitly }) {
                    writes.insert(target);
                }
            }
        }
        writes
    }

    /// A name with an owner outside the body: a write to it does not create a
    /// local, so its value is not this body's to initialize.
    fn owned_outside_body(&mut self, name: &Name) -> bool {
        !self.assignment_can_declare_implicit_local(name)
            || self.bare_global_claimed(name)
            || self.global_read_export(name).is_some()
            || is_self_name(&name.as_str().fold_lower())
    }

    /// Reports every local read that some executable path reaches with the
    /// variable unassigned. A body that may be missing statements or edges, or
    /// whose analysis did not converge, proves nothing and reports nothing.
    fn check_definite_init(&mut self) {
        use dataflow::definite_init::analyze_definite_init;

        if self.local_reads.is_empty() || hir_def::body::events::hir_suppressed(&self.body) {
            return;
        }
        let body = Arc::clone(&self.body);
        let sources = definite_init::tracked_name_sources(
            &body,
            self.implicit_locals.values().map(|info| &info.name),
        );
        let names = sources.into_iter().filter(|name| !self.owned_outside_body(name)).collect();
        let tracked = definite_init::Tracked::new(&body, names);
        if tracked.width() == 0 {
            return;
        }
        let body_events = self.flow.events(self.db);
        let definite_init::Collected { events, during, mut candidates } =
            definite_init::collect(&body, &body_events, &tracked, &self.local_reads, &|arg| {
                declared_argument_passing_of(self.db, &self.call_arg_bindings, arg)
            });
        if candidates.is_empty()
            || (events.stmt.is_empty() && events.header.is_empty() && events.loop_var.is_empty())
        {
            return;
        }
        let Some(result) = analyze_definite_init(
            self.flow.cfg(self.db),
            (*body).clone(),
            Arc::new(events),
            dataflow::DEFAULT_MAX_ITERATIONS,
        ) else {
            return;
        };
        candidates.sort_by_key(|candidate| candidate.expr.into_raw().into_u32());
        for candidate in candidates {
            let unassigned = result
                .state_before(candidate.point)
                .is_some_and(|state| state.is_initialized(candidate.bit) == Some(false));
            if !unassigned
                || during.get(&candidate.point).is_some_and(|bits| bits.contains(&candidate.bit))
            {
                continue;
            }
            let Some(witness) = result.witness(candidate.point, candidate.bit) else {
                continue;
            };
            let path =
                definite_init::path_kind(&body, &result, &witness, candidate.owner, candidate.bit);
            self.push_inference_diagnostic(InferenceDiagnostic::UninitializedRead {
                expr: candidate.expr,
                name: candidate.name,
                path,
            });
        }
    }

    fn charge_deferred_cfg_walk(&self, cfg: &cfg::ControlFlowGraph) -> bool {
        if !self.reaching_defs_deferred {
            return true;
        }
        let mut cancel = || self.db.unwind_if_revision_cancelled();
        let walk_work = cfg.vertex_count().saturating_add(cfg.edge_count()).max(1);
        let accepted = charge_deferred_reaching_defs(
            &self.reaching_defs_work_remaining,
            &self.reaching_defs_work_spent,
            &self.reaching_defs_since_cancel,
            walk_work,
            &mut cancel,
        );
        if !accepted {
            self.reaching_defs_skipped.set(true);
        }
        accepted
    }

    /// Whether a live assignment of `flow_key` in a compatible compile scope reaches `stmt_id`
    /// along executable CFG edges (including exception edges leaving protected statements of a
    /// `Попытка`).
    ///
    /// Plain reaching definitions do not cross possible-failure edges, and executable reaching
    /// definitions intentionally omit writes followed only by non-raising assignments so the
    /// value walk does not type a handler from a write whose value cannot reach it. Name
    /// declaration still holds whenever any live protected assignment precedes the handler.
    fn handler_receives_write(
        &mut self,
        stmt_id: StmtId,
        flow_key: &NormName,
        reaching: &dataflow::reaching_defs::ReachingDefsResult,
        read_scope: CompileEnvScope,
    ) -> bool {
        if !self.body_has_try {
            return false;
        }
        let Some(assign_stmts) = self.body_assignment_stmts.get(flow_key) else {
            return false;
        };
        let mut compatible_blocks: Vec<cfg::NodeIndex> = assign_stmts
            .iter()
            .copied()
            .filter(|assign_stmt| {
                self.body_stmt_scopes
                    .get(assign_stmt)
                    .is_some_and(|scope| scope.may_overlap(read_scope))
            })
            .filter_map(|assign_stmt| reaching.block_of_stmt(assign_stmt))
            .collect();
        if compatible_blocks.is_empty() {
            return false;
        }
        let Some(read_block) = reaching.block_of_stmt(stmt_id) else {
            return false;
        };

        let mut cfg_opt: Option<Arc<cfg::ControlFlowGraph>> = None;
        if self.live_cfg_vertices.is_none() {
            let Some(cfg) = self.flow_cfg() else {
                return false;
            };
            if !self.charge_deferred_cfg_walk(&cfg) {
                return false;
            }
            let Some(start) = cfg.start() else {
                return false;
            };
            let live = cfg.reachable_vertices(start, |kind| kind.is_executable());
            self.live_cfg_vertices = Some(live);
            cfg_opt = Some(cfg);
        }

        let live = self.live_cfg_vertices.as_ref().expect("populated above");
        if !live.contains(&read_block) {
            return false;
        }
        compatible_blocks.retain(|block| live.contains(block));
        if compatible_blocks.is_empty() {
            return false;
        }

        if !self.reaching_cfg_vertices.contains_key(&read_block) {
            let cfg = match cfg_opt {
                Some(cfg) => cfg,
                None => match self.flow_cfg() {
                    Some(cfg) => cfg,
                    None => return false,
                },
            };
            if !self.charge_deferred_cfg_walk(&cfg) {
                return false;
            }
            let predecessors = cfg.reaching_vertices(read_block, |kind| kind.is_executable());
            self.reaching_cfg_vertices.insert(read_block, predecessors);
        }

        let predecessors = self.reaching_cfg_vertices.get(&read_block).expect("populated above");
        compatible_blocks.into_iter().any(|block| predecessors.contains(&block))
    }

    fn assignment_overlaps_scope(
        &self,
        def: &dataflow::reaching_defs::Definition,
        read_scope: CompileEnvScope,
    ) -> bool {
        matches!(
            def.def_site,
            dataflow::reaching_defs::DefSite::Assignment(stmt_raw)
                if self
                    .body_stmt_scopes
                    .get(&StmtId::from_raw(stmt_raw))
                    .is_some_and(|scope| scope.may_overlap(read_scope))
        )
    }

    /// Whether a compatible implicit assignment actually reaches this read.
    /// The assignment may carry `Unknown` and still establish local ownership.
    fn implicit_local_reaches(&mut self, use_expr: ExprId, name: &Name) -> bool {
        if !self.assignment_can_declare_implicit_local_at(name, use_expr) {
            return false;
        }
        let key = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let read_scope = self.compile_scope_at_expr(use_expr);
        if let Some(stmt_id) = self.enclosing_stmt_of(use_expr) {
            if let Some(reaching) = self.reaching_defs() {
                if let Some(defs) = reaching.defs_for_var_at_stmt(name.as_str(), stmt_id) {
                    return defs.iter().any(|def| self.assignment_overlaps_scope(def, read_scope))
                        || self.handler_receives_write(stmt_id, &flow_key, &reaching, read_scope);
                }
            }
        }

        // Recovery/effective bodies may lack dataflow. Keep the sequential
        // fallback without allowing a write from a disjoint environment or a
        // later assignment to declare this read.
        let Some(info) = self.implicit_locals.get(&key) else {
            return false;
        };
        let use_index = use_expr.into_raw().into_u32();
        info.assignments.iter().any(|assignment| {
            assignment.target.into_raw().into_u32() < use_index
                && self
                    .enclosing_stmt_of(assignment.target)
                    .and_then(|stmt| self.body_stmt_scopes.get(&stmt))
                    .is_some_and(|scope| scope.may_overlap(read_scope))
        })
    }

    /// The type an enclosing `Если ТипЗнч(Х) = Тип("Т")` fixes for the receiver `Х` of a call
    /// inside its branch (or `<>` in the `Иначе`): exactly `Т`, whatever the definitions
    /// reaching the call say.
    ///
    /// Sequential inference types `Х` by its textually last assignment, which can be one the
    /// check rules out (`Х = ЭтотОбъект` before `Если ТипЗнч(Х) = Тип("ДанныеФормыСтруктура")`),
    /// and a method looked up on that stale type is reported missing. A `Т` nothing resolves
    /// is a gap in resolution, so the receiver is of no known type there rather than of the
    /// type from before the check.
    ///
    /// The fact is about the value that flowed into the `Если`: a definition made inside it, or
    /// one a call may have written unseen, is another value and leaves the receiver as typed.
    fn type_checked_receiver(&mut self, receiver_expr: ExprId) -> Option<TypeId> {
        use crate::narrow::{checked_type_by_name, guard_var};

        if !self.db.type_narrowing_enabled() || self.in_dead_branch || self.in_dead_mode {
            return None;
        }
        let Expr::Path(name) = self.body.expr(receiver_expr) else {
            return None;
        };
        let name = name.clone();
        let use_stmt = self.enclosing_stmt_of(receiver_expr)?;
        // A guard whose callee a declaration takes over is that function's call, not a check.
        // Guards are walked from innermost `Если` to outermost, and within one `Если` from the
        // latest clause (`ИначеЕсли`) to the earliest (`Если`); the first guard whose value still
        // reaches the read without being overwritten wins.
        let guards = crate::narrow::branch_guards_for_stmt(&self.body, use_stmt);
        for same_if in guards.chunk_by(|a, b| a.if_stmt == b.if_stmt) {
            for branch in same_if.iter().rev() {
                if !guard_var(&branch.guard).eq_ignore_case(&name)
                    || branch.exact_type_name().is_none()
                    || self.any_call_name_shadowed(&branch.callees)
                {
                    continue;
                }
                if self.name_rewritten_within_branch(receiver_expr, &name, use_stmt, branch) {
                    continue;
                }
                let type_name = branch.exact_type_name()?;
                return Some(
                    checked_type_by_name(self.db, type_name).unwrap_or_else(|| self.db.unknown()),
                );
            }
        }
        None
    }

    /// Whether `name` is guaranteed to be shadowed by a parameter or local binding in every
    /// compilation mode that admits `read_scope`.
    fn body_definitely_declares_binding_at(
        &self,
        name: &Name,
        read_scope: Option<CompileEnvScope>,
    ) -> bool {
        use hir_def::execution_env::EnvFlags;

        let key = NormName::intern(name.as_str());
        if self.param_names.contains(&key) {
            return true;
        }
        let Some(scopes) = self.body_binding_scopes.get(&key) else {
            return false;
        };
        let Some(rs) = read_scope else {
            return false;
        };
        if rs.server_true.is_empty() && rs.server_false.is_empty() {
            return false;
        }
        let mut covered_st = EnvFlags::EMPTY;
        let mut covered_sf = EnvFlags::EMPTY;
        for s in scopes.iter().flatten() {
            covered_st = covered_st | s.server_true;
            covered_sf = covered_sf | s.server_false;
        }
        rs.server_true.without(covered_st).is_empty()
            && rs.server_false.without(covered_sf).is_empty()
    }

    fn live_body_declares_binding(&self, name: &Name) -> bool {
        let key = NormName::intern(name.as_str());
        self.param_names.contains(&key)
            || self
                .body_binding_scopes
                .get(&key)
                .is_some_and(|scopes| scopes.iter().any(Option::is_some))
    }

    /// Whether the value `name` holds at `read` may differ from the one the `Если` branch
    /// guard tested: a definition made after the guard reaches the read along an executable CFG
    /// path without re-testing the guard (direct assignment, loop-variable binding, call/Execute
    /// may-write, or — for a module variable — any call or `ЭтотОбъект.<name>` write that can
    /// mutate module state). Without a reaching-definitions solution or CFG region an absence of
    /// writes is unproven, so it answers true.
    fn name_rewritten_within_branch(
        &mut self,
        read: ExprId,
        name: &Name,
        use_stmt: StmtId,
        branch: &crate::narrow::BranchGuard,
    ) -> bool {
        use dataflow::reaching_defs::{DefSite, WriteEventKind};
        use hir_def::body::events::EvalPoint;

        if hir_def::body::events::hir_suppressed(&self.body) {
            return true;
        }
        let read_scope = self.body_stmt_scopes.get(&use_stmt).copied();
        let stmt_may_coexist =
            |scopes: &FxHashMap<StmtId, CompileEnvScope>, stmt: StmtId| -> bool {
                let Some(write_scope) = scopes.get(&stmt).copied() else {
                    return false;
                };
                read_scope.map_or(!write_scope.dead_mode, |rs| write_scope.may_overlap(rs))
            };
        let target_norm = NormName::intern(name.as_str());
        let Some(defs) = self.executable_reaching_defs() else {
            return true;
        };
        let Some(cfg) = self.flow_cfg() else {
            return true;
        };
        let Some(region) =
            crate::narrow::GuardToReadRegion::compute(&self.body, &cfg, branch, read)
        else {
            return true;
        };
        let Some(mut pending) = crate::possible_writes::defs_reaching_read(
            &self.body,
            &defs,
            name.as_str(),
            read,
            use_stmt,
        ) else {
            return true;
        };
        let mut visited_non_rebinds: FxHashSet<StmtId> = FxHashSet::default();
        while let Some(def) = pending.pop() {
            let id = match def.def_site {
                DefSite::Assignment(stmt) => {
                    let stmt_id = StmtId::from_raw(stmt);
                    if !stmt_may_coexist(&self.body_stmt_scopes, stmt_id) {
                        continue;
                    }
                    if !region.stmt_can_precede_read(&cfg, stmt_id) {
                        continue;
                    }
                    let is_direct_rebind = matches!(
                        self.body.stmt(stmt_id),
                        Stmt::Assign { target, .. }
                            if matches!(self.body.expr_idx(*target), Expr::Path(_))
                                && !self
                                    .rejected_assignment_targets
                                    .contains(&ExprId::from_idx(*target))
                    );
                    if is_direct_rebind {
                        return true;
                    }
                    if visited_non_rebinds.insert(stmt_id) {
                        // Indexed assignments (`Х[0] = 1`) and rejected targets still kill prior
                        // definitions of the base name in reaching definitions; walk through them
                        // to inspect the definitions and call writes that reached this statement.
                        let Some(prior) = defs.defs_for_var_at_stmt(name.as_str(), stmt_id) else {
                            return true;
                        };
                        pending.extend(prior);
                        pending.extend(
                            defs.possible_writes_at(EvalPoint::Stmt(stmt_id), name.as_str()),
                        );
                    }
                    continue;
                }
                DefSite::ForLoop(binding) | DefSite::ForEachLoop(binding) => {
                    let loop_stmt = self.body.stmts_iter().find_map(|(stmt_id, stmt)| match stmt {
                        Stmt::For { var, .. } | Stmt::ForEach { var, .. }
                            if BindingId::from_idx(*var) == binding =>
                        {
                            Some(stmt_id)
                        }
                        _ => None,
                    });
                    if loop_stmt.is_some_and(|s| !stmt_may_coexist(&self.body_stmt_scopes, s)) {
                        continue;
                    }
                    if region.loop_binding_in_region(&cfg, binding) {
                        return true;
                    }
                    continue;
                }
                DefSite::MayWrite(id) => id,
                _ => continue,
            };
            let Some(write) = defs.write(id) else {
                return true;
            };
            let write_stmt = match write.point {
                EvalPoint::Stmt(stmt) => Some(stmt),
                EvalPoint::Header(expr) => self.enclosing_stmt_of(expr),
            };
            if write_stmt.is_some_and(|s| !stmt_may_coexist(&self.body_stmt_scopes, s)) {
                continue;
            }
            let writes_after = match write.kind {
                WriteEventKind::Argument { call, .. } => {
                    region.call_can_precede_read(&self.body, &cfg, write.point, call, read)
                }
                WriteEventKind::Execute => match write.point {
                    EvalPoint::Stmt(stmt) => region.stmt_can_precede_read(&cfg, stmt),
                    EvalPoint::Header(_) => true,
                },
            };
            if !writes_after {
                continue;
            }
            let rebinding = crate::possible_writes::rebinding(
                self.db,
                &self.body,
                &self.call_arg_bindings,
                &defs,
                &def,
            );
            let rebinds = match rebinding {
                Some(crate::possible_writes::Rebinding::Cannot) => false,
                Some(crate::possible_writes::Rebinding::Certain) => true,
                Some(crate::possible_writes::Rebinding::Unattested) => {
                    // `self.call_arg_bindings` is populated in walk order, so a call in a later
                    // sibling argument or on a loop back-edge may not be bound yet; resolve its
                    // parameter passing directly before assuming it can rebind.
                    !matches!(
                        write.kind,
                        WriteEventKind::Argument { call, position, .. }
                            if self.unvisited_call_arg_passing(call, position as usize)
                                == Some(bsl_platform::ParamPassing::ByVal)
                    )
                }
                None => false,
            };
            if rebinds {
                return true;
            }
        }
        // A module-level `Перем` or application-module exported variable (even one sharing a name
        // with a platform built-in) can be mutated by any call or `Выполнить` along an executable
        // path between the guard and the read; a current-module `Перем` can also be written
        // through `ЭтотОбъект.<name>` or a local alias of `ЭтотОбъект`.
        let shadowed_by_local = self.body_definitely_declares_binding_at(name, read_scope);
        let is_own_module_var = !shadowed_by_local
            && self.get_resolver().resolve_module_variable(self.db, name).is_some();
        let is_app_global_var =
            !shadowed_by_local && !is_own_module_var && self.global_read_export(name).is_some();
        if is_own_module_var || is_app_global_var {
            for stmt_events in defs.events().stmts() {
                if !stmt_may_coexist(&self.body_stmt_scopes, stmt_events.stmt) {
                    continue;
                }
                if stmt_events.execute && region.stmt_can_precede_read(&cfg, stmt_events.stmt) {
                    return true;
                }
                if is_own_module_var {
                    if let Stmt::Assign { target, .. } = self.body.stmt(stmt_events.stmt) {
                        let self_write_base = classify_self_write_target(&self.body, *target)
                            .and_then(|(base, kind)| match kind {
                                SelfWriteTarget::Name(n) if n == target_norm => Some(base),
                                SelfWriteTarget::AnyDynamic => Some(base),
                                SelfWriteTarget::Name(_) => None,
                            });
                        if let Some(base) = self_write_base {
                            if region.stmt_can_precede_read(&cfg, stmt_events.stmt) {
                                let ruled_out = match self.body.expr_idx(base) {
                                    Expr::New { .. } | Expr::Literal(_) => true,
                                    Expr::Path(base_name) => defs
                                        .defs_for_var_at_stmt(base_name.as_str(), stmt_events.stmt)
                                        .is_some_and(|base_defs| {
                                            !base_defs.is_empty()
                                                && base_defs.iter().all(|d| {
                                                    let DefSite::Assignment(def_raw) = d.def_site
                                                    else {
                                                        return false;
                                                    };
                                                    let def_stmt = StmtId::from_raw(def_raw);
                                                    match self.body.stmt(def_stmt) {
                                                        Stmt::Assign {
                                                            target: def_target,
                                                            value,
                                                        } if matches!(
                                                            self.body.expr_idx(*def_target),
                                                            Expr::Path(_)
                                                        ) && !matches!(
                                                            self.body.expr_idx(*value),
                                                            Expr::Path(_)
                                                        ) =>
                                                        {
                                                            self.expr_types
                                                                .get(&ExprId::from_idx(*value))
                                                                .is_some_and(|&ty| {
                                                                    !type_may_be_module_self(
                                                                        self.db, ty,
                                                                    )
                                                                })
                                                        }
                                                        _ => false,
                                                    }
                                                })
                                        }),
                                    _ => false,
                                };
                                if !ruled_out {
                                    return true;
                                }
                            }
                        }
                    }
                }
                for root in &stmt_events.roots {
                    for c in &root.calls {
                        if region.call_can_precede_read(&self.body, &cfg, root.point, c.call, read)
                            && self.call_may_mutate_module_state(c.call)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Resolves the passing direction of `position`-th argument of a call that `infer_expr` has
    /// not visited yet (e.g. a later sibling argument or a call on a loop back-edge).
    fn unvisited_call_arg_passing(
        &mut self,
        call: ExprId,
        position: usize,
    ) -> Option<bsl_platform::ParamPassing> {
        let Expr::Call { callee, args } = self.body.expr(call) else {
            return None;
        };
        let arg_count = args.len();
        match self.body.expr_idx(*callee).clone() {
            Expr::Path(name) => {
                let reachable = self.find_reachable_local_methods(&name);
                if !reachable.is_empty() {
                    let all_by_val = reachable.iter().all(|method| {
                        user_param_passing(
                            self.db,
                            crate::call_resolution::UserMethodId::from(method.id),
                            position,
                        ) == Some(bsl_platform::ParamPassing::ByVal)
                    });
                    return if all_by_val {
                        Some(bsl_platform::ParamPassing::ByVal)
                    } else {
                        Some(bsl_platform::ParamPassing::ByRef)
                    };
                }
                let key = NormName::intern(name.as_str());
                let exports = self.global_export_map();
                if let Some(export) = exports.get(&key) {
                    if let [variant] = export.variants.as_slice() {
                        return user_param_passing(
                            self.db,
                            crate::call_resolution::UserMethodId::from(variant.method),
                            position,
                        );
                    }
                    return None;
                }
                if self.global_surface_partly_unknown
                    || self.implicit_self_surface_partly_unknown()
                    || self.bare_receiver_shadows_global_call(&name, arg_count)
                {
                    return None;
                }
                let sigs = builtin::builtin_functions().get(name.as_str())?;
                let callable = builtin::builtin_functions().callable_id(name.as_str())?;
                let mut seen_matching = false;
                for (ordinal, sig) in sigs.iter().enumerate() {
                    let max = sig.max_args().map(|m| m as usize);
                    if arg_count < sig.required_count() || max.is_some_and(|m| arg_count > m) {
                        continue;
                    }
                    seen_matching = true;
                    let call_sig = sig.to_call_signature(self.db, callable, ordinal);
                    if call_sig.params.get(position).and_then(|p| p.passing)
                        != Some(bsl_platform::ParamPassing::ByVal)
                    {
                        return None;
                    }
                }
                seen_matching.then_some(bsl_platform::ParamPassing::ByVal)
            }
            Expr::Field { base, field } => {
                let Expr::Path(mod_name) = self.body.expr_idx(base) else {
                    return None;
                };
                let mod_name = mod_name.clone();
                let key = NormName::intern(mod_name.as_str());
                // Only treat `mod_name` as a common module when nothing in the body, module,
                // global context, or implicit self surface can shadow it as a value receiver.
                let assigned_in_live_body = self
                    .body_assignment_scopes
                    .get(&key)
                    .is_some_and(|scopes| scopes.iter().any(|s| s.is_some()));
                if self.live_body_declares_binding(&mod_name)
                    || assigned_in_live_body
                    || self.get_resolver().resolve_module_variable(self.db, &mod_name).is_some()
                    || self.global_read_export(&mod_name).is_some()
                    || self.global_surface_partly_unknown
                    || self.implicit_self_surface_partly_unknown()
                    || is_self_name(&mod_name.as_str().fold_lower())
                    || bsl_platform::PlatformGlobalCatalog::instance()
                        .lookup(mod_name.as_str())
                        .is_some()
                {
                    return None;
                }
                let resolver = self.get_resolver();
                if self.implicit_self_surface_owns_name(&resolver, &mod_name)
                    || crate::form_self::resolve_form_self_property(self.db, &resolver, &mod_name)
                        .is_some()
                    || crate::form_items::resolve_ordinary_form_controls(
                        self.db, &resolver, &mod_name,
                    )
                    .is_some()
                    || crate::this_object_attr::standard_member_presence_unknown(
                        self.db, &resolver, &mod_name,
                    )
                {
                    return None;
                }
                let res = crate::method_resolution::resolve_qualified_call(
                    self.db, &mod_name, &field, &resolver,
                )
                .ok()?;
                user_param_passing(
                    self.db,
                    crate::call_resolution::UserMethodId::from(res.method_id),
                    position,
                )
            }
            _ => None,
        }
    }

    /// True when the `Если` branch holding this call rules out every definition
    /// that reaches it.
    ///
    /// `Если Х = Неопределено … Иначе Х.Метод()` proves `Х` is not `Неопределено`
    /// in the `Иначе` branch. A value inference could only type through a lossy
    /// path — a query whose text is glued together at run time, say — comes back
    /// as a confident `Неопределено` rather than an honest unknown, and that is
    /// exactly the type the branch rules out. With every reaching definition
    /// ruled out, no type is established for the receiver here at all, so
    /// "method not found" is unprovable and reporting it is a false positive.
    ///
    /// Deliberately narrower than the guard itself: one surviving definition is
    /// enough to keep the diagnostic, and a definition made inside the guarded
    /// `Если` is left alone — the condition tested the value that flowed into the
    /// statement, not one assigned after it. A definition that establishes no
    /// type of its own — a BSL parameter, an element of an untyped collection —
    /// has nothing to survive with, so it does not hold the diagnostic open.
    fn branch_guard_rules_out_every_reaching_def(&mut self, receiver_expr: ExprId) -> bool {
        use crate::narrow::{apply_branch_guard, branch_guards_for_stmt, guard_var, GuardVerdict};

        let Expr::Path(name) = self.body.expr(receiver_expr) else {
            return false;
        };
        let name = name.clone();
        let Some(use_stmt) = self.enclosing_stmt_of(receiver_expr) else {
            return false;
        };
        let mut guards = Vec::new();
        for branch in branch_guards_for_stmt(&self.body, use_stmt) {
            if guard_var(&branch.guard).eq_ignore_case(&name)
                && !self.any_call_name_shadowed(&branch.callees)
            {
                guards.push(branch);
            }
        }
        if guards.is_empty() {
            return false;
        }

        let Some(reaching) = self.reaching_assignment_types(receiver_expr, name.as_str()) else {
            return false;
        };
        if reaching.is_empty() {
            return false;
        }
        reaching.iter().all(|def| {
            // A definition establishing no type of its own — a BSL parameter, an
            // element of an untyped collection — cannot keep the miss provable
            // either. `Unknown` and `Any` carry no arms, so they say as little as
            // no record at all.
            let Some(ty) = def.ty else {
                return true;
            };
            if self.is_unknown(ty) || matches!(self.db.lookup_type(ty), TypeKind::Any) {
                return true;
            }
            guards.iter().any(|branch| {
                // Only a definition made inside the guarded `Если` escapes the
                // guard; a binding is never inside one.
                let made_inside_the_guard = def.stmt.is_some_and(|def_stmt| {
                    crate::narrow::stmt_covers_stmt(&self.body, branch.if_stmt, def_stmt.to_idx())
                });
                !made_inside_the_guard
                    && apply_branch_guard(self.db, &branch.guard, branch.on_true, ty)
                        == GuardVerdict::Contradicted
            })
        })
    }

    /// Whether the call whose callee is `callee` may yield a value of no known type: some user
    /// method it resolved to takes its type from its body, and the body returns such a value on
    /// some path. The type of the call says nothing of that value, so a receiver read from it is
    /// no closed receiver.
    fn call_result_open(&self, callee: ExprId) -> bool {
        self.user_call_targets
            .get(&callee)
            .is_some_and(|targets| targets.iter().any(|method| self.method_result_open(*method)))
    }

    fn method_result_open(&self, method_id: hir_def::MethodId) -> bool {
        match self.effective_local_entry(method_id) {
            Some(entry) => entry.open,
            None => crate::method_resolution::result_open_from_body(self.db, method_id),
        }
    }

    fn is_expr_unknown(&self, expr: ExprId) -> bool {
        self.expr_types.get(&expr).is_none_or(|ty| self.is_unknown(*ty))
    }

    fn is_dead_stmt(&self, stmt: StmtId) -> bool {
        self.dead_stmts.contains(&stmt)
            || self.body_stmt_scopes.get(&stmt).is_some_and(|scope| scope.dead_mode)
    }

    /// Whether the value of `expr` may be one of no known type, following the writes that reach
    /// a local, a copy of one, a member or an element read from the value, and the arms of a
    /// conditional expression.
    ///
    /// A call to a user method is as open as that method (and, for a member call, its receiver),
    /// whatever provisional type it carries during recursion: structural walking before checking
    /// `Unknown` keeps a provisional recursive `Unknown` in a local or member chain from latching
    /// `open_result = true`. With `untyped`, a leaf expression inference could not type counts as
    /// open too; without it only the result of an open call does, which is what a verdict about a
    /// typed receiver needs.
    // shortcut: uses Salsa-memoised non-executable `reaching_defs` (does not track Try/Except
    // exception edges, CFG-unreachable writes after jumps, post-loop reads, or partial `x[i] = v`
    // writes), upgrade in #1225 when an affordable executable-flow path is added.
    fn value_may_be_open(
        &mut self,
        expr: ExprId,
        untyped: bool,
        member_read: bool,
        seen: &mut FxHashSet<(ExprId, bool)>,
    ) -> bool {
        if !seen.insert((expr, member_read)) {
            return false;
        }
        let node = self.body.expr(expr).clone();
        match node {
            Expr::Call { callee, .. }
                if self.user_call_targets.contains_key(&ExprId::from_idx(callee)) =>
            {
                let callee_id = ExprId::from_idx(callee);
                if self.call_result_open(callee_id) {
                    return true;
                }
                match self.body.expr(callee_id).clone() {
                    Expr::Field { base, .. } => {
                        self.value_may_be_open(ExprId::from_idx(base), untyped, true, seen)
                    }
                    _ => false,
                }
            }
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                let base_id = ExprId::from_idx(base);
                self.value_may_be_open(base_id, untyped, true, seen)
                    || (untyped && !self.is_expr_unknown(base_id) && self.is_expr_unknown(expr))
            }
            Expr::MethodCall { receiver, .. } => {
                let recv_id = ExprId::from_idx(receiver);
                self.value_may_be_open(recv_id, untyped, true, seen)
                    || (untyped && !self.is_expr_unknown(recv_id) && self.is_expr_unknown(expr))
            }
            Expr::Call { callee, .. } => match self.body.expr_idx(callee).clone() {
                Expr::Field { base, .. } => {
                    let base_id = ExprId::from_idx(base);
                    self.value_may_be_open(base_id, untyped, true, seen)
                        || (untyped && !self.is_expr_unknown(base_id) && self.is_expr_unknown(expr))
                }
                _ => untyped && self.is_expr_unknown(expr),
            },
            Expr::Await { expr: inner } => {
                self.value_may_be_open(ExprId::from_idx(inner), untyped, member_read, seen)
            }
            Expr::Ternary { then_expr, else_expr, .. } => {
                let then_id = ExprId::from_idx(then_expr);
                let else_id = ExprId::from_idx(else_expr);
                self.value_may_be_open(then_id, untyped, member_read, seen)
                    || self.value_may_be_open(else_id, untyped, member_read, seen)
                    || (untyped
                        && !self.is_expr_unknown(then_id)
                        && !self.is_expr_unknown(else_id)
                        && self.is_expr_unknown(expr))
            }
            Expr::Path(name) => {
                if !untyped {
                    // Checking a container's runtime type (`Структура`, `Массив`, `Соответствие`)
                    // proves the container itself, not the types of its fields or elements.
                    let closes_checked = |checked: TypeId| {
                        !member_read
                            || !match self.db.lookup_type(checked) {
                                TypeKind::Structure(_)
                                | TypeKind::Array(_)
                                | TypeKind::Map(_)
                                | TypeKind::ValueList(_)
                                | TypeKind::ValueTable(_)
                                | TypeKind::ValueTableRow(_) => true,
                                TypeKind::PlatformObject(facet) => {
                                    crate::method_lookup::is_platform_name_str(
                                        facet.name.as_str(),
                                        "СтрокаТаблицыЗначений",
                                        "ValueTableRow",
                                    )
                                }
                                _ => false,
                            }
                    };
                    if self.checked_receivers.get(&expr).copied().is_some_and(closes_checked) {
                        return false;
                    }
                    if let Some(ty) = self.expr_types.get(&expr).copied() {
                        if self.type_checked_receiver(expr).is_some_and(|checked| {
                            closes_checked(checked)
                                && self.confirmed_by_type_check(ty, checked).is_some()
                        }) {
                            return false;
                        }
                    }
                }
                if !self.body_writes_name(&name) || self.reaching_defs_deferred {
                    return untyped && self.is_expr_unknown(expr);
                }
                let use_stmt = self.enclosing_stmt_of(expr);
                let defs = use_stmt.and_then(|stmt| {
                    use hir_def::body::events::EvalPoint;
                    let body_defs = self.reaching_defs()?;
                    let raw =
                        match body_defs.events().point_of(expr).unwrap_or(EvalPoint::Stmt(stmt)) {
                            EvalPoint::Header(header) => {
                                body_defs.defs_for_var_at_header(name.as_str(), header)?
                            }
                            EvalPoint::Stmt(_) => {
                                body_defs.defs_for_var_at_stmt(name.as_str(), stmt)?
                            }
                        };
                    Some(self.reaching_defs_of(raw))
                });
                let (Some(stmt), Some(mut defs)) = (use_stmt, defs) else {
                    return untyped && self.is_expr_unknown(expr);
                };
                if let LoopRebind::Inside(innermost) =
                    self.enclosing_loop_rebind(name.as_str(), stmt.to_idx())
                {
                    let covers = |s: StmtId| {
                        crate::narrow::stmt_covers_stmt(&self.body, innermost, s.to_idx())
                    };
                    let target_name = NormName::intern(name.as_str());
                    let overwritten_before_read = match self.body.stmt_idx(innermost) {
                        Stmt::ForEach { body, .. } | Stmt::For { body, .. } => {
                            self.overwritten_before_read_in_stmts(body, target_name, stmt.to_idx())
                        }
                        _ => false,
                    };
                    defs.retain(|def| def.possible_write || def.stmt.is_some_and(covers));
                    if !overwritten_before_read && !self.is_dead_stmt(StmtId::from_idx(innermost)) {
                        if let Stmt::ForEach { collection, .. } =
                            self.body.stmt_idx(innermost).clone()
                        {
                            let coll_id = ExprId::from_idx(collection);
                            if self.value_may_be_open(coll_id, untyped, true, seen) {
                                return true;
                            }
                            if untyped && !self.is_expr_unknown(coll_id) {
                                let coll_ty = self
                                    .expr_types
                                    .get(&coll_id)
                                    .copied()
                                    .unwrap_or_else(|| self.db.unknown());
                                let elem_known = self
                                    .register_records_element_ty(coll_id, coll_ty)
                                    .or_else(|| {
                                        crate::iteration_lookup::resolve_iter_element_ty(
                                            self.db, coll_ty,
                                        )
                                    })
                                    .is_some_and(|ty| !self.is_unknown(ty));
                                if !elem_known {
                                    return true;
                                }
                            }
                        }
                    }
                }
                defs.into_iter().any(|def| match def.stmt {
                    Some(stmt_id) => {
                        if self.is_dead_stmt(stmt_id) {
                            return false;
                        }
                        match self.body.stmt(stmt_id).clone() {
                            Stmt::Assign { value, .. } => self.value_may_be_open(
                                ExprId::from_idx(value),
                                untyped,
                                member_read,
                                seen,
                            ),
                            _ => false,
                        }
                    }
                    // A parameter or a declaration of no known type holds whatever the caller or
                    // the initializer gave; one that never got a value holds `Неопределено`.
                    None => {
                        untyped
                            && (def.possible_write
                                || (def.binding.is_some()
                                    && def.ty.is_none_or(|ty| self.is_unknown(ty))))
                    }
                })
            }
            _ => untyped && self.is_expr_unknown(expr),
        }
    }

    /// Whether `target_name` is unconditionally assigned in `stmts` (or in the nested branch
    /// covering `target_stmt`) before reaching `target_stmt` without a label intervening.
    fn overwritten_before_read_in_stmts(
        &self,
        stmts: &[StmtIdx],
        target_name: NormName,
        target_stmt: StmtIdx,
    ) -> bool {
        let mut overwritten = false;
        for &s in stmts {
            if s == target_stmt {
                return overwritten;
            }
            if crate::narrow::stmt_covers_stmt(&self.body, s, target_stmt) {
                if overwritten {
                    return true;
                }
                let nested: Option<&[StmtIdx]> = match self.body.stmt_idx(s) {
                    Stmt::If(if_stmt) => [&if_stmt.then_branch[..]]
                        .into_iter()
                        .chain(if_stmt.elsif_branches.iter().map(|(_, b)| &b[..]))
                        .chain(if_stmt.else_branch.as_deref())
                        .find(|b| {
                            b.iter().any(|&child| {
                                crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                            })
                        }),
                    Stmt::PreprocIf(pre) => [&pre.then_branch[..]]
                        .into_iter()
                        .chain(pre.elsif_branches.iter().map(|(_, _, b)| &b[..]))
                        .chain(pre.else_branch.as_deref())
                        .find(|b| {
                            b.iter().any(|&child| {
                                crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                            })
                        }),
                    Stmt::While { body, .. }
                    | Stmt::For { body, .. }
                    | Stmt::ForEach { body, .. } => Some(&body[..]),
                    Stmt::Try { body, except } => [&body[..], &except[..]].into_iter().find(|b| {
                        b.iter().any(|&child| {
                            crate::narrow::stmt_covers_stmt(&self.body, child, target_stmt)
                        })
                    }),
                    _ => None,
                };
                return nested.is_some_and(|branch| {
                    self.overwritten_before_read_in_stmts(branch, target_name, target_stmt)
                });
            }
            if matches!(self.body.stmt_idx(s), Stmt::Label(_)) {
                overwritten = false;
            } else if !self.is_dead_stmt(StmtId::from_idx(s))
                && matches!(
                    self.body.stmt_idx(s),
                    Stmt::Assign { target, .. }
                        if matches!(
                            self.body.expr_idx(*target),
                            Expr::Path(lhs) if NormName::intern(lhs.as_str()) == target_name
                        )
                )
            {
                overwritten = true;
            }
        }
        false
    }

    /// Whether this method may return a value of no known type: its return type is the union of
    /// the types it returns that are known, and says nothing of the others.
    fn returns_open_value(&mut self) -> bool {
        if self.return_expr_ids.is_empty() {
            return false;
        }
        let return_exprs = self.return_expr_ids.clone();
        let mut seen = FxHashSet::default();
        return_exprs.into_iter().any(|expr| {
            if self.enclosing_stmt_of(expr).is_some_and(|stmt| self.is_dead_stmt(stmt)) {
                return false;
            }
            self.value_may_be_open(expr, true, false, &mut seen)
        })
    }

    /// Whether the receiver of a verdict may hold the result of a call that is open. Such a
    /// receiver has the type of the values the call is known to give and may be anything else.
    fn receiver_may_hold_open_result(&mut self, receiver: ExprId) -> bool {
        !self.user_call_targets.is_empty()
            && self.value_may_be_open(receiver, false, false, &mut FxHashSet::default())
    }

    /// True when `receiver_expr` holds a metadata description with a closed member list on
    /// every path reaching it, and none of those descriptions has `field`.
    ///
    /// The walk types a local by its textually latest write, which at a merge (`Если`,
    /// a loop back-edge) is one path's type only, and a chain or a loop element read through
    /// such a local inherits that one path. A receiver whose types cannot all be vouched for
    /// leaves the member possibly present.
    fn description_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            crate::field_lookup::is_closed_metadata_description(self.db, ty)
                && self.lacks_field(ty, field)
        })
    }

    /// True when `receiver_expr` holds, on every path reaching it, the attribute collection
    /// of a declared object lacking `field`. The walk types a local by its textually latest
    /// write, so another path may hold the collection of an object that owns the name.
    fn attribute_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        let obj_resolver =
            crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            crate::field_lookup::is_checked_attribute_collection(self.db, &obj_resolver, ty)
                && self.lacks_field(ty, field)
        })
    }

    /// True when `receiver_expr` holds, on every path reaching it, a platform object whose
    /// member surface the curated overlays attest as complete, and none of those objects has
    /// `field`.
    ///
    /// The attested surface answers for the type the walk saw, and the walk saw one path only:
    /// a local written with a structure before an `Если` and with a range inside it reads as
    /// the range after `КонецЕсли`, although the structure path may well own the member.
    fn platform_field_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            self.is_closed_platform_object(ty, MemberSurface::Fields) && self.lacks_field(ty, field)
        })
    }

    /// Whether `expr` names this managed form's own items collection (`Элементы`,
    /// `ЭтаФорма.Элементы`, `ЭтотОбъект.Элементы` — unshadowed), rather than another
    /// form's `Элементы` or a local that merely shares the `ВсеЭлементыФормы` type.
    fn is_current_form_items_expr(&self, expr: ExprId) -> bool {
        match self.body.expr(expr) {
            Expr::Path(name) => {
                crate::form_items::is_managed_items_name(name)
                    && matches!(
                        self.bare_name_resolutions.get(&expr),
                        Some((BareNameOrigin::FormMember, ty))
                            if crate::form_items::is_form_items_collection_ty(self.db, *ty)
                    )
            }
            Expr::Field { base, field } => {
                let base_id = ExprId::from_idx(*base);
                crate::form_items::is_managed_items_name(field)
                    && !self.in_method_without_form_context()
                    && matches!(
                        self.bare_name_resolutions.get(&base_id),
                        Some((BareNameOrigin::SelfName, _))
                    )
                    && self.expr_types.get(&expr).is_some_and(|ty| {
                        crate::form_items::is_form_items_collection_ty(self.db, *ty)
                    })
            }
            _ => false,
        }
    }

    /// Whether the receiver is a form control declared in this managed form's `Form.xml`
    /// whose item set the form itself fixes, which is the proof
    /// [`Self::types_on_every_path`] uses for such a field.
    ///
    /// The every-path gate guards against a receiver that is a local holding another type on
    /// another path. `Элементы.<Имя>` (or `ЭтаФорма.Элементы.<Имя>` /
    /// `ЭтотОбъект.Элементы.<Имя>`) is no such thing: the items collection of this managed
    /// form cannot be rebound, and an element already resolved to `TypeKind::FormControl`
    /// comes from the form description itself (platform-generated items absent from
    /// `Form.xml` remain `Unknown` and never reach here). We still require that the module
    /// never mutates the item set and that an extension's `Form.xml` does not list the same
    /// item name.
    fn form_control_fixed_by_the_form(&self, receiver_expr: ExprId) -> bool {
        let Expr::Field { base, field: item } = self.body.expr(receiver_expr) else {
            return false;
        };
        if !self
            .expr_types
            .get(&receiver_expr)
            .is_some_and(|ty| matches!(self.db.lookup_type(*ty), TypeKind::FormControl { .. }))
        {
            return false;
        }
        let items_expr = ExprId::from_idx(*base);
        if !self.is_current_form_items_expr(items_expr) {
            return false;
        }
        let resolver = self.get_resolver();
        crate::form_items::managed_form_items_closed(self.db, &resolver)
            && !self.extension_form_lists_item(item)
    }

    /// The method counterpart of [`Self::platform_field_miss_holds_on_every_path`]: a
    /// parameter written with a range on one path still holds the caller's value on the
    /// other, and that value may well have the method.
    fn platform_method_miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        method: &hir_def::Name,
    ) -> bool {
        self.miss_holds_on_every_path(receiver_expr, |ty| {
            self.is_closed_platform_object(ty, MemberSurface::Methods)
                && (self.is_platform_member_removed(ty, method, false)
                    || crate::method_lookup::lookup_method(self.db, ty, method).is_none())
        })
    }

    /// The element of `Для Каждого Набор Из <Документ>.Движения`: the record set of each
    /// register the document writes to, as its `RegisterRecords` lists them.
    ///
    /// The platform types the collection as `КоллекцияДвижений`, whose element its help
    /// names only generically, so the element is known once the document is: the
    /// collection read off a document object (`Объект.Движения`, `ЭтотОбъект.Движения`) or
    /// the bare `Движения` of the document's own object module. A document this file
    /// cannot see, one an extension adopts (the extension may add registers), one that
    /// writes to no register, or a listed register the configuration does not have leaves
    /// the element unknown.
    fn register_records_element_ty(
        &mut self,
        collection: ExprId,
        coll_ty: TypeId,
    ) -> Option<TypeId> {
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(coll_ty) else {
            return None;
        };
        let collection_name = facet.name.fold_lower();
        if collection_name != "коллекциядвижений" && collection_name != "registerrecordscollection"
        {
            return None;
        }
        let document = match self.body.expr(collection) {
            Expr::Field { base, field } if is_register_records_name(field.as_str()) => {
                let base_ty = self.expr_types.get(&ExprId::from_idx(*base)).copied()?;
                let base_ty = crate::this_object::coerce_to_metadata_ref_id(self.db, base_ty)
                    .unwrap_or(base_ty);
                match self.db.lookup_type(base_ty) {
                    TypeKind::MetadataRef(facet)
                        if facet.kind == hir_def::ty::MetadataKind::DocumentObject
                            && facet.config_id == ConfigId::Root =>
                    {
                        facet.name.as_str().to_string()
                    }
                    _ => return None,
                }
            }
            Expr::Path(name) if is_register_records_name(name.as_str()) => {
                let name = name.clone();
                if !matches!(
                    self.resolve_bare_name(&name, collection, BareNameUse::ReadValue),
                    BareNameResolution::Resolved { origin: BareNameOrigin::ObjectMember, .. }
                ) {
                    return None;
                }
                let resolver = self.get_resolver();
                let (mdo_type, owner) =
                    crate::this_object::resolve_this_object_owner(self.db, &resolver)?;
                if mdo_type != bsl_metadata::MdoType::Document {
                    return None;
                }
                owner.as_str().to_string()
            }
            _ => return None,
        };
        let object = self.db.resolve_metadata_object(
            self.context_file_id,
            bsl_metadata::MdoType::Document,
            &document,
        )?;
        if object.object_belonging() == bsl_metadata::ObjectBelonging::Adopted {
            return None;
        }
        let records = object.register_records();
        if records.is_empty() {
            return None;
        }
        let mut sets = Vec::with_capacity(records.len());
        for (mdo_type, register) in records {
            let kind = hir_def::ty::MetadataKind::record_set_kind_for(*mdo_type)?;
            self.db.resolve_register(self.context_file_id, *mdo_type, register.as_str())?;
            sets.push(self.db.metadata_ref(kind, register.as_str().to_string(), &RootConfigCtx));
        }
        Some(if sets.len() == 1 { sets[0] } else { self.db.union(sets) })
    }

    /// The name a method miss on a union of register record sets is reported against, when
    /// no arm owns the method: neither a platform member of the set nor a method of the
    /// register's record set module. An arm that might own it — a module body nobody read
    /// included — keeps the call silent.
    fn record_sets_miss_receiver_name(
        &self,
        receiver_ty: TypeId,
        method_name: &hir_def::Name,
    ) -> Option<hir_def::Name> {
        let TypeKind::Union(arms) = self.db.lookup_type(receiver_ty) else {
            return None;
        };
        let resolver = self.get_resolver();
        let mut names = Vec::with_capacity(arms.len());
        for arm in arms.iter().copied() {
            let TypeKind::MetadataRef(facet) = self.db.lookup_type(arm) else {
                return None;
            };
            if !is_record_set_kind(facet.kind) {
                return None;
            }
            if !matches!(
                crate::method_resolution::resolve_user_call(self.db, arm, method_name, &resolver),
                crate::method_resolution::UserCallTarget::NotUserMethod
            ) || crate::method_lookup::lookup_method(self.db, arm, method_name).is_some()
            {
                return None;
            }
            names.push(receiver_display_name(self.db, arm)?.as_str().to_string());
        }
        (!names.is_empty()).then(|| hir_def::Name::new(&names.join(", ")))
    }

    /// A platform object whose extracted `surface` (its methods or its properties, as the
    /// caller's verdict needs) is attested as complete for the served corpus. A homonym is
    /// refused here as well as by the verification itself, so the verdict does not rest on an
    /// unseen detail of the other module's contract.
    fn is_closed_platform_object(&self, ty: TypeId, surface: MemberSurface) -> bool {
        let Some(name) = self.closed_platform_type_candidate(ty) else {
            return false;
        };
        let platform = bsl_platform::PlatformData::instance();
        platform_object_surface_is_closed(platform, &name, surface)
    }

    /// A system enumeration (`РежимДиалогаВопрос`, `Символы`) whose value list is attested as
    /// complete. The bare name denotes it on every path, since the platform names it globally
    /// and a local of that name is a different receiver, and a value it lacks fails at run
    /// time instead of reading as an unknown shape. An unread global body may export that
    /// name and shadow the enumeration, so then the bare name denotes nothing certain.
    fn is_attested_system_enum(&self, ty: TypeId) -> bool {
        if self.global_surface_partly_unknown {
            return false;
        }
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(ty) else {
            return false;
        };
        let target = self.db.target_platform_version();
        bsl_platform::PlatformGlobalCatalog::instance()
            .lookup_for_target(target.as_deref(), &facet.name)
            .is_some_and(|symbol| symbol.kind == bsl_platform::PlatformGlobalKind::SystemEnum)
            // The values of a system enumeration are listed among its properties.
            && self.is_closed_platform_object(ty, MemberSurface::Fields)
    }

    /// The platform type name a receiver answers to when its member surface may be judged
    /// against the attestations: a platform object by its own name, a form control whose
    /// platform type chain has a single entry (such as `КнопкаФормы`, with no form-item
    /// extension type attached), and a value table, which the walk keeps as a kind of its own
    /// to carry its columns, by the platform type it is. The columns live on the rows, so the
    /// table's own members are the platform's whatever the columns.
    fn closed_platform_type_candidate(&self, ty: TypeId) -> Option<String> {
        match self.db.lookup_type(ty) {
            TypeKind::PlatformObject(facet) => Some(facet.name.clone()),
            TypeKind::FormControl { kind, .. } => {
                let chain = hir_def::ty::form_control_platform_type_chain(*kind);
                (chain.len() == 1).then(|| chain[0].to_string())
            }
            TypeKind::ValueTable(_) => Some("ТаблицаЗначений".to_string()),
            // These kinds each denote exactly one platform type. The name is what the
            // attestation list is keyed by; a kind with no attestation simply stays open.
            TypeKind::Array(_) => Some("Массив".to_string()),
            TypeKind::Map(_) => Some("Соответствие".to_string()),
            TypeKind::Structure(_) => Some("Структура".to_string()),
            TypeKind::ValueList(_) => Some("СписокЗначений".to_string()),
            TypeKind::Query { .. } => Some("Запрос".to_string()),
            _ => None,
        }
    }

    /// False when a write reaching the local `receiver_expr` is read through may hold a value
    /// with `field`.
    ///
    /// The writes are followed through [`Self::types_on_every_path`] with
    /// [`PathWalk::inferred_leaves`], so a write is judged by the type inferred for its own
    /// right-hand side unless that value is itself read through a local, whose writes are then
    /// judged in turn; a member, an index or a method call of a local holds one type only when
    /// the local does. A receiver read through no local written in this body answers true. A
    /// parameter or a declaration reaching the read, a loop element of an unknown collection and
    /// an untyped write may hold anything. A value a call writes through a by-reference argument
    /// or `Выполнить` assigns is not among the writes, as for any other read of the object.
    fn metadata_miss_holds_on_every_write(
        &self,
        receiver_expr: ExprId,
        field: &hir_def::Name,
    ) -> bool {
        if !self.read_through_local(receiver_expr) {
            return true;
        }
        let mut walk = PathWalk { inferred_leaves: true, ..PathWalk::default() };
        let Some(types) = self.types_on_every_path(receiver_expr, &mut walk) else {
            return false;
        };
        !types.is_empty() && types.iter().all(|ty| self.value_certainly_lacks_field(*ty, field))
    }

    /// Whether `expr` is a local written in this body, or a member, an index or a method call
    /// whose receiver chain starts at one.
    fn read_through_local(&self, expr: ExprId) -> bool {
        match self.body.expr(expr) {
            Expr::Path(name) => self.body_writes_name(name),
            Expr::Field { base, .. } | Expr::Index { base, .. } => {
                self.read_through_local(ExprId::from_idx(*base))
            }
            Expr::MethodCall { receiver, .. } => {
                self.read_through_local(ExprId::from_idx(*receiver))
            }
            Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                Expr::Field { base, .. } => self.read_through_local(ExprId::from_idx(*base)),
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether a value of `ty` cannot answer `field`: an empty value, or a metadata object whose
    /// field set is closed and lacks it. Every alternative of a union must be such a value.
    fn value_certainly_lacks_field(&self, ty: TypeId, field: &hir_def::Name) -> bool {
        match self.db.lookup_type(ty) {
            TypeKind::Undefined | TypeKind::Null => true,
            TypeKind::Union(arms) => {
                arms.iter().all(|arm| self.value_certainly_lacks_field(*arm, field))
            }
            TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. } => {
                let obj_resolver =
                    crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
                !crate::field_enum::metadata_fields_open(self.db, &obj_resolver, ty)
                    && self.lacks_field(ty, field)
            }
            _ => false,
        }
    }

    /// True when every type `receiver_expr` can hold on the paths reaching it is a closed
    /// receiver lacking the member; false when that set cannot be vouched for.
    fn miss_holds_on_every_path(
        &self,
        receiver_expr: ExprId,
        closed_without_member: impl Fn(TypeId) -> bool,
    ) -> bool {
        let Some(types) = self.types_on_every_path(receiver_expr, &mut PathWalk::default()) else {
            return false;
        };
        !types.is_empty() && types.iter().all(|ty| closed_without_member(*ty))
    }

    /// Whether neither the fields nor the manager members of `ty` answer to `field`.
    fn lacks_field(&self, ty: TypeId, field: &hir_def::Name) -> bool {
        let obj_resolver =
            crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        crate::field_lookup::lookup_field(self.db, &obj_resolver, ty, field)
            .filter(|info| {
                !matches!(info.origin, crate::field_enum::FieldOrigin::PlatformProperty { .. })
                    || !self.is_platform_member_removed(ty, field, true)
            })
            .is_none()
            && crate::manager_lookup::lookup_manager_field(self.db, &obj_resolver, ty, field)
                .is_none()
    }

    /// Every type `expr` can hold on the paths reaching it, or `None` when that set cannot be
    /// vouched for.
    ///
    /// A member read or an index takes its type from its receiver alone, so it is vouched for
    /// when the receiver's every type is the one the walk saw; a field `Элементы.<Имя>` of this
    /// managed form's own closed item set is vouched for by the form description through
    /// [`Self::form_control_fixed_by_the_form`], alongside a configuration metadata root and
    /// an attested system enum. A local is vouched for through
    /// the right-hand sides of the writes reaching it and the collection of the loop that
    /// binds it. A constructor that writes its type name is that type on every path. A local
    /// being resolved that is reached again — a write that reads its own
    /// target (`Описание = Описание.Родитель` in a loop) — vouches for nothing. With
    /// [`PathWalk::inferred_leaves`] a method call is vouched for like a member read, and any
    /// other call, a literal, a constructor and a global by their own inferred type, and a
    /// local by the writes reaching it, without the entry value of a path that never assigns
    /// it. A call or `Выполнить` that may have rebound the local unseen vouches for nothing
    /// when [`PathWalk::weigh_possible_writes`] is set, and is passed over otherwise.
    fn types_on_every_path(&self, expr: ExprId, walk: &mut PathWalk) -> Option<Vec<TypeId>> {
        const MAX_DEPTH: usize = 16;
        // A branch that checked the type fixed it on every path reaching the use inside it.
        if let Some(checked) = self.checked_receivers.get(&expr) {
            return Some(vec![*checked]);
        }
        let through_receiver = |receiver: &hir_def::hir::ExprIdx, walk: &mut PathWalk| {
            let receiver = ExprId::from_idx(*receiver);
            let walked = self.expr_types.get(&receiver).copied()?;
            let receiver_types = self.types_on_every_path(receiver, walk)?;
            if receiver_types.is_empty() || receiver_types.iter().any(|ty| *ty != walked) {
                return None;
            }
            Some(vec![self.expr_types.get(&expr).copied()?])
        };
        match self.body.expr(expr) {
            Expr::Field { .. } if self.form_control_fixed_by_the_form(expr) => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            Expr::Field { base, .. } | Expr::Index { base, .. } => through_receiver(base, walk),
            Expr::MethodCall { receiver, .. } if walk.inferred_leaves => {
                through_receiver(receiver, walk)
            }
            Expr::Call { callee, .. } if walk.inferred_leaves => {
                match self.body.expr_idx(*callee) {
                    Expr::Field { base, .. } => through_receiver(base, walk),
                    _ => Some(vec![self.expr_types.get(&expr).copied()?]),
                }
            }
            Expr::Literal(_) | Expr::New { .. } | Expr::Array(_) if walk.inferred_leaves => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            Expr::Path(name) => {
                if let Some(known) = walk.resolved.get(&expr) {
                    return known.clone();
                }
                if walk.active.contains(&expr) || walk.active.len() >= MAX_DEPTH {
                    return None;
                }
                // A module-level `Перем` or application-module export (not shadowed by a local
                // declaration or parameter) can be mutated by any call without being passed as
                // an argument, so intraprocedural reaching definitions cannot vouch for its type.
                if walk.reject_shared_vars {
                    let read_scope = self
                        .enclosing_stmt_of(expr)
                        .and_then(|stmt| self.body_stmt_scopes.get(&stmt).copied());
                    let shadowed_by_local = !matches!(self.owner, DefWithBodyId::ModuleCode)
                        && self.body_definitely_declares_binding_at(name, read_scope);
                    if !shadowed_by_local
                        && (self.get_resolver().resolve_module_variable(self.db, name).is_some()
                            || self
                                .global_read_exports
                                .as_ref()
                                .is_some_and(|e| e.contains_key(&NormName::intern(name.as_str()))))
                    {
                        return None;
                    }
                }
                if !self.body_writes_name(name) {
                    // Not a local: only the configuration root and an attested system
                    // enumeration, which the platform names globally, are the same on every
                    // path, unless the walk trusts the value's own inferred type.
                    let ty = self.expr_types.get(&expr).copied()?;
                    return (walk.inferred_leaves
                        || crate::field_lookup::is_configuration_metadata_root(self.db, ty)
                        || self.is_attested_system_enum(ty))
                    .then(|| vec![ty]);
                }
                let use_stmt = self.enclosing_stmt_of(expr)?;
                let reaching = match walk.own_defs.clone() {
                    Some(defs) => {
                        let mut found = if walk.weigh_possible_writes {
                            crate::possible_writes::defs_reaching_read(
                                &self.body,
                                &defs,
                                name.as_str(),
                                expr,
                                use_stmt,
                            )?
                        } else {
                            use hir_def::body::events::EvalPoint;
                            let point =
                                defs.events().point_of(expr).unwrap_or(EvalPoint::Stmt(use_stmt));
                            match point {
                                EvalPoint::Header(header) => {
                                    defs.defs_for_var_at_header(name.as_str(), header)?
                                }
                                EvalPoint::Stmt(_) => {
                                    defs.defs_for_var_at_stmt(name.as_str(), use_stmt)?
                                }
                            }
                        };
                        // A path that never assigns the local gives no value of its own: what
                        // the walk vouches for is the values the body gives it.
                        if !walk.require_known_on_every_path {
                            found.retain(|def| {
                                !matches!(def.def_site, dataflow::reaching_defs::DefSite::Unknown)
                            });
                        }
                        if walk.weigh_possible_writes {
                            // A possible write can lead back to this read through the callee's
                            // receiver. A cycle supplies no proof that the write is harmless.
                            walk.active.push(expr);
                            found.retain(|def| {
                                match crate::possible_writes::rebinding(
                                    self.db,
                                    &self.body,
                                    &self.call_arg_bindings,
                                    &defs,
                                    def,
                                ) {
                                    Some(crate::possible_writes::Rebinding::Cannot) => {
                                        !self.rebinding_cannot_is_proved(def, &defs, walk)
                                    }
                                    Some(crate::possible_writes::Rebinding::Unattested)
                                        if walk.require_known_on_every_path =>
                                    {
                                        !self.method_preserves_argument(def, &defs, walk)
                                    }
                                    _ => true,
                                }
                            });
                            walk.active.pop();
                        } else {
                            found.retain(|def| {
                                !matches!(
                                    def.def_site,
                                    dataflow::reaching_defs::DefSite::MayWrite(_)
                                )
                            });
                        }
                        self.reaching_defs_of(found)
                    }
                    None => {
                        let point = self.read_point(use_stmt)?;
                        let mut defs = self.reaching_definitions_at(point, name.as_str())?;
                        let interrupted =
                            self.writes_reaching_through_a_handler(point, name.as_str(), &defs)?;
                        defs.extend(interrupted);
                        self.reaching_defs_of(defs)
                    }
                };
                // A write the analysis cannot read leaves a value no definition accounts for:
                // the executable reaching definitions carry it as a possible write at the place
                // that may perform it, so it reaches a read ordered after it and no other.
                if !walk.inferred_leaves
                    && self.rebinding_write_may_reach(expr, name.as_str(), use_stmt)
                {
                    return None;
                }
                let use_stmt = use_stmt.to_idx();
                let sources = self.loop_aware_definitions(name.as_str(), use_stmt, reaching)?;
                walk.active.push(expr);
                let types = self.types_of_definitions(&sources, walk);
                walk.active.pop();
                walk.resolved.insert(expr, types.clone());
                types
            }
            Expr::New { type_name: Some(_), .. } => {
                Some(vec![self.expr_types.get(&expr).copied()?])
            }
            _ => None,
        }
    }

    fn types_of_definitions(
        &self,
        sources: &[DefinitionSource],
        walk: &mut PathWalk,
    ) -> Option<Vec<TypeId>> {
        let mut types = Vec::new();
        for source in sources {
            match *source {
                DefinitionSource::Value(value) => {
                    types.extend(self.types_on_every_path(value, walk)?);
                }
                DefinitionSource::LoopElement(collection) => {
                    for collection_ty in self.types_on_every_path(collection, walk)? {
                        let element = crate::iteration_lookup::resolve_iter_element_ty(
                            self.db,
                            collection_ty,
                        )
                        .filter(|ty| !self.is_unknown(*ty))?;
                        types.push(element);
                    }
                }
                DefinitionSource::Opaque => return None,
            }
        }
        let mut seen = FxHashSet::default();
        types.retain(|ty| seen.insert(*ty));
        Some(types)
    }

    /// Whether the body declares `name` or writes it, i.e. whether it names a local rather
    /// than a global.
    fn body_writes_name(&self, name: &hir_def::Name) -> bool {
        let written = self.body_written_names.get_or_init(|| {
            let mut names = FxHashSet::default();
            for (_, binding) in self.body.bindings_iter() {
                names.insert(NormName::intern(binding.name.as_str()));
            }
            for (_, stmt) in self.body.stmts_iter() {
                if let Stmt::Assign { target, .. } = stmt {
                    if let Expr::Path(written) = self.body.expr_idx(*target) {
                        names.insert(NormName::intern(written.as_str()));
                    }
                }
            }
            names
        });
        written.contains(&NormName::intern(name.as_str()))
    }

    /// The statement at which reaching definitions are taken for a read in `stmt`.
    ///
    /// A loop header is not a statement of any block, so for a read in it (the collection of
    /// `Для Каждого`, the bounds of `Для`) the definitions are taken at the first statement
    /// of the loop body: those made before the loop together with those coming round the
    /// back-edge, which is no narrower than what the header reads.
    fn read_point(&self, stmt: StmtId) -> Option<StmtId> {
        match self.body.stmt(stmt) {
            Stmt::For { body, .. } | Stmt::ForEach { body, .. } => {
                body.first().map(|first| StmtId::from_idx(*first))
            }
            _ => Some(stmt),
        }
    }

    /// Where the definitions of `var_key` reaching `use_stmt` take their values, with loop
    /// variables put back. `None` when no set can be vouched for.
    ///
    /// Reaching definitions do not see a `Для`/`Для Каждого` header rebind its variable: the
    /// header is not a statement of any block. Inside a loop over the name, writes made
    /// before the loop still look as if they reached and the loop's own element does not.
    /// Inside the innermost such loop the element and the writes made in that loop's body
    /// are what can reach; outside every such loop, a loop of the name may have left its
    /// last element behind, and nothing is vouched for.
    fn enclosing_loop_rebind(&self, var_key: &str, use_stmt: StmtIdx) -> LoopRebind {
        let loop_vars = self.body_loop_vars.get_or_init(|| {
            let mut map: FxHashMap<NormName, Vec<StmtIdx>> = FxHashMap::default();
            for (id, stmt) in self.body.stmts_iter() {
                if let Stmt::For { var, .. } | Stmt::ForEach { var, .. } = stmt {
                    let name = NormName::intern(self.body.binding_idx(*var).name.as_str());
                    map.entry(name).or_default().push(id.to_idx());
                }
            }
            map
        });
        let Some(loops) = loop_vars.get(&NormName::intern(var_key)) else {
            return LoopRebind::NoLoop;
        };

        let covers = |outer: StmtIdx, inner: StmtIdx| {
            crate::narrow::stmt_covers_stmt(&self.body, outer, inner)
        };
        // The loop's own statement owns its collection expression, which is read before
        // the variable is rebound, so a read there is not inside the loop.
        let enclosing: Vec<StmtIdx> = loops
            .iter()
            .copied()
            .filter(|loop_stmt| *loop_stmt != use_stmt && covers(*loop_stmt, use_stmt))
            .collect();
        let Some(innermost) = enclosing
            .iter()
            .copied()
            .find(|candidate| enclosing.iter().all(|other| covers(*other, *candidate)))
        else {
            return LoopRebind::Ambiguous;
        };
        if loops.iter().any(|other| *other != innermost && covers(innermost, *other)) {
            return LoopRebind::Ambiguous;
        }
        LoopRebind::Inside(innermost)
    }

    fn loop_aware_definitions(
        &self,
        var_key: &str,
        use_stmt: StmtIdx,
        reaching: Vec<ReachingDef>,
    ) -> Option<Vec<DefinitionSource>> {
        let innermost = match self.enclosing_loop_rebind(var_key, use_stmt) {
            LoopRebind::NoLoop => {
                return Some(reaching.iter().map(|def| self.definition_source(def)).collect());
            }
            LoopRebind::Ambiguous => return None,
            LoopRebind::Inside(innermost) => innermost,
        };
        let covers = |outer: StmtIdx, inner: StmtIdx| {
            crate::narrow::stmt_covers_stmt(&self.body, outer, inner)
        };

        let element = match self.body.stmt_idx(innermost) {
            Stmt::ForEach { collection, .. } => {
                DefinitionSource::LoopElement(ExprId::from_idx(*collection))
            }
            _ => DefinitionSource::Opaque,
        };
        let mut definitions = vec![element];
        definitions.extend(
            reaching
                .iter()
                // A possible write comes only from the executable solution, where the loop
                // header rebinds the name outright: one reaching a read inside the loop was
                // made in it.
                .filter(|def| {
                    def.possible_write
                        || def.stmt.is_some_and(|stmt| covers(innermost, stmt.to_idx()))
                })
                .map(|def| self.definition_source(def)),
        );
        Some(definitions)
    }

    /// Whether a `Rebinding::Cannot` verdict taken from the forward walk's call binding holds on
    /// every path reaching the call's receiver.
    fn rebinding_cannot_is_proved(
        &self,
        def: &dataflow::reaching_defs::Definition,
        defs: &dataflow::reaching_defs::ReachingDefsResult,
        walk: &mut PathWalk,
    ) -> bool {
        use dataflow::reaching_defs::{DefSite, WriteEventKind};

        let DefSite::MayWrite(id) = def.def_site else { return false };
        let Some(WriteEventKind::Argument { call, .. }) = defs.write(id).map(|w| w.kind) else {
            return false;
        };
        let receiver = match self.body.expr(call) {
            Expr::New { .. } => return true,
            Expr::Call { callee, .. } => match self.body.expr_idx(*callee) {
                Expr::Field { base, .. } => ExprId::from_idx(*base),
                _ => return true,
            },
            Expr::MethodCall { receiver, .. } => ExprId::from_idx(*receiver),
            _ => return false,
        };
        if self.checked_receivers.contains_key(&receiver) {
            return false;
        }
        let Some(walked) = self.expr_types.get(&receiver).copied() else {
            return false;
        };
        if matches!(self.db.lookup_type(walked), TypeKind::Union(_)) {
            return false;
        }
        matches!(
            self.types_on_every_path(receiver, walk).as_deref(),
            Some([proved]) if *proved == walked
        )
    }

    fn definition_source(&self, def: &ReachingDef) -> DefinitionSource {
        if def.possible_write {
            return DefinitionSource::Opaque;
        }
        match def.stmt.map(|stmt| self.body.stmt(stmt)) {
            Some(Stmt::Assign { target, value })
                if matches!(self.body.expr_idx(*target), Expr::Path(_)) =>
            {
                DefinitionSource::Value(ExprId::from_idx(*value))
            }
            _ => DefinitionSource::Opaque,
        }
    }

    /// The definitions of `var_key` reaching `use_expr`. `None` overall when
    /// reaching definitions are unavailable for the owner.
    fn reaching_assignment_types(
        &self,
        use_expr: ExprId,
        var_key: &str,
    ) -> Option<Vec<ReachingDef>> {
        self.reaching_assignment_types_at(self.enclosing_stmt_of(use_expr)?, var_key)
    }

    /// The definitions of `var_key` reaching the start of `stmt_id`.
    fn reaching_assignment_types_at(
        &self,
        stmt_id: StmtId,
        var_key: &str,
    ) -> Option<Vec<ReachingDef>> {
        Some(self.reaching_defs_of(self.reaching_definitions_at(stmt_id, var_key)?))
    }

    /// The assignments of `var_key` that reach the start of `stmt_id` only through the handler
    /// of a `Попытка`, absent from `seen`. Reaching definitions over every edge hand the handler
    /// the state before the protected statements, so an assignment an exception interrupts part
    /// way through them is missing there; the executable solution follows the exceptional exit
    /// of each protected point and carries it. Only assignments are taken: the executable
    /// solution also sees a loop header rebind its variable, which the caller puts back itself.
    /// A statement no execution reaches has no state there and no write reaches it this way.
    /// `None` when the executable solution is unavailable: the set of writes is then unproven.
    fn writes_reaching_through_a_handler(
        &self,
        stmt_id: StmtId,
        var_key: &str,
        seen: &[dataflow::reaching_defs::Definition],
    ) -> Option<Vec<dataflow::reaching_defs::Definition>> {
        use dataflow::reaching_defs::DefSite;

        let executable = self.executable_reaching_defs()?;
        let defs = executable.defs_for_var_at_stmt(var_key, stmt_id).unwrap_or_default();
        Some(
            defs.into_iter()
                .filter(|def| matches!(def.def_site, DefSite::Assignment(_)))
                .filter(|def| !seen.contains(def))
                .collect(),
        )
    }

    /// The definitions of `var_key` reaching the start of `stmt_id`, over every edge.
    fn reaching_definitions_at(
        &self,
        stmt_id: StmtId,
        var_key: &str,
    ) -> Option<Vec<dataflow::reaching_defs::Definition>> {
        let body_defs = self.reaching_defs()?;
        body_defs.defs_for_var_at_stmt(var_key, stmt_id)
    }

    /// Whether a call or `Выполнить` may have rebound `key` before `read` in `stmt`. A body
    /// whose lowering may have lost a write proves no absence of one.
    fn rebinding_write_may_reach(&self, read: ExprId, key: &str, stmt: StmtId) -> bool {
        if hir_def::body::events::hir_suppressed(&self.body) {
            return true;
        }
        let Some(defs) = self.executable_reaching_defs() else {
            return true;
        };
        crate::possible_writes::rebinding_write_reaches(
            self.db,
            &self.body,
            &self.call_arg_bindings,
            &defs,
            key,
            read,
            stmt,
        )
    }

    /// The values the definitions give, for typing a read. A possible write
    /// gives no known value: whether the callee or `Выполнить` wrote anything
    /// is not known here, so it stays among the definitions as a source of
    /// unknown type, and no value is proved on a path it reaches.
    fn reaching_defs_of(&self, defs: Vec<dataflow::reaching_defs::Definition>) -> Vec<ReachingDef> {
        defs.into_iter()
            .map(|def| match def.def_site {
                dataflow::reaching_defs::DefSite::Assignment(stmt_raw) => {
                    let stmt = StmtId::from_raw(stmt_raw);
                    let ty = match self.body.stmt(stmt) {
                        Stmt::Assign { value, .. } => {
                            self.expr_types.get(&ExprId::from_idx(*value)).copied()
                        }
                        _ => None,
                    };
                    ReachingDef { stmt: Some(stmt), binding: None, ty, possible_write: false }
                }
                // A binding is not a statement, but inference does record a
                // type for it when it could work one out — a `Для` counter
                // has one, a BSL parameter usually does not.
                dataflow::reaching_defs::DefSite::Parameter(binding)
                | dataflow::reaching_defs::DefSite::VarDecl(binding)
                | dataflow::reaching_defs::DefSite::ForLoop(binding)
                | dataflow::reaching_defs::DefSite::ForEachLoop(binding) => ReachingDef {
                    stmt: None,
                    binding: Some(binding),
                    ty: self.binding_types.get(&binding).copied(),
                    possible_write: false,
                },
                dataflow::reaching_defs::DefSite::Unknown => {
                    ReachingDef { stmt: None, binding: None, ty: None, possible_write: false }
                }
                dataflow::reaching_defs::DefSite::MayWrite(_) => {
                    ReachingDef { stmt: None, binding: None, ty: None, possible_write: true }
                }
            })
            .collect()
    }

    /// A `&НаСервереБезКонтекста` / `&НаКлиентеНаСервереБезКонтекста` method has no
    /// form in scope: there a bare `Элементы = …` or `Параметры = …` declares a local,
    /// as the platform runs it, instead of writing the form's property.
    fn in_method_without_form_context(&self) -> bool {
        !crate::owner_has_form_context(self.db, self.context_file_id, self.owner)
    }

    /// Gives a parameter the fields its doc-comment declares, for use inside the method's own body.
    ///
    /// The materialised signature serves calls from the outside; within the body a parameter is a
    /// binding with no reaching write, and bare-name resolution answers `Unknown` for it. Without
    /// this seed a documented structure is offered at every call site and nowhere in the method
    /// that receives it.
    ///
    /// Ordinary modules only: effective (`&ИзменениеИКонтроль`) and weaving inference build their
    /// symbols differently, and are left exactly as they were.
    fn seed_documented_structure_parameters(&mut self) {
        let DefWithBodyId::Method(local_id) = self.owner else {
            return;
        };
        if self.local_symbols.is_some() || self.weaving_base.is_some() {
            return;
        }

        let module = hir_def::ModuleId::new(self.context_file_id);
        let method_id = hir_def::MethodId { module, local_id };
        let Some(method_symbol) = self.db.interface_method(method_id) else {
            return;
        };
        if method_symbol.docs.is_none() {
            return;
        }

        let signature = crate::method_resolution::materialise_signature(
            self.db,
            &method_symbol,
            self.db.map_key_types_enabled(),
        );
        // A parameter documented by pointing at another method is seeded from that method's
        // documentation; one documented inline keeps the type the signature already lowered.
        let referenced = crate::doc_see::doc_see_signature_query(
            self.db,
            hir_def::MethodIdInput::new(self.db, method_id),
        );
        for (index, (binding, ty)) in
            self.body.params().zip(signature.params.iter().copied()).enumerate()
        {
            let ty = referenced.param(index).unwrap_or(ty);
            if !crate::lower::doc_structure::is_doc_structure(self.db, ty)
                && !crate::lower::doc_structure::is_doc_keyed_map(self.db, ty)
                && !crate::lower::doc_structure::is_doc_query_result_selection(self.db, ty)
            {
                continue;
            }
            self.binding_types.insert(binding, ty);
            let name = NormName::intern(self.body.binding(binding).name.as_str());
            self.var_types.insert(name, ty);
        }
    }

    /// Collects the body's literal-key map facts and keeps constructor answers only for roots
    /// that are locals of this body: a parameter or a name owned outside the body was something
    /// else before the constructor ran.
    fn collect_map_key_facts(&mut self) -> Option<crate::map_keys::MapKeyFacts> {
        if !self.db.map_key_types_enabled() || !crate::map_keys::body_reads_literal_key(&self.body)
        {
            return None;
        }
        let mut facts = crate::map_keys::collect_map_key_facts(&self.body);
        let params: FxHashSet<String> = self
            .body
            .params()
            .map(|binding| self.body.binding(binding).name.as_str().fold_lower())
            .collect();
        let rejected: FxHashSet<String> = facts
            .answer_roots()
            .into_iter()
            .filter(|root| params.contains(root) || self.owned_outside_body(&Name::new(root)))
            .collect();
        facts.retain_roots(|root| !rejected.contains(root));
        Some(facts)
    }

    pub fn infer_all(&mut self) {
        self.infer_all_inner(true);
    }

    fn infer_all_without_definite_init(&mut self) {
        self.infer_all_inner(false);
    }

    fn infer_all_inner(&mut self, check_definite_init: bool) {
        let _p = tracing::debug_span!("infer_all").entered();

        self.structure_shapes = if !crate::structure_keys::body_constructs_structure(&self.body) {
            // No `Новый Структура` in this body → no tracked root → skip collection and the Stage-2
            // forwarder entirely (keeps the feature off the hot path for most bodies).
            FxHashMap::default()
        } else {
            use crate::structure_keys::{collect_structure_shapes, SeedRoots};
            // Stage 2 interprocedural forwarding is ordinary-modules only — effective
            // (`&ИзменениеИКонтроль`) and weaving inference use separate symbol contexts and are
            // out of scope, so no forwarder is built there (byte-identical Stage-1 behaviour).
            let ordinary = self.local_symbols.is_none() && self.weaving_base.is_none();
            if ordinary {
                let resolver = self.get_resolver();
                let module = hir_def::ModuleId::new(self.context_file_id);
                // Callee summaries come from the memoised (acyclic) query, so reading them here does
                // not couple inference's fixpoint with a second one.
                let summarize = |mid: hir_def::MethodId| {
                    crate::structure_param_keys::structure_param_keys_query(
                        self.db,
                        hir_def::MethodIdInput::new(self.db, mid),
                    )
                    .clone()
                };
                let forwarder = crate::structure_param_keys::Forwarder::new(
                    self.db,
                    &resolver,
                    module,
                    &self.body,
                    self.body_env,
                    &summarize,
                );
                collect_structure_shapes(&self.body, SeedRoots::NewLiterals, Some(&forwarder))
            } else {
                collect_structure_shapes(&self.body, SeedRoots::NewLiterals, None)
            }
        };

        self.map_key_facts = self.collect_map_key_facts();

        self.seed_documented_structure_parameters();

        let stmts: Vec<StmtIdx> = self.body.body_stmts_typed().to_vec();
        self.infer_stmts(&stmts);

        // Not every expr belongs to a statement: a parameter's default value
        // hangs off its binding, so the statement walk never reaches it. Such
        // exprs are typed here for the IDE layer (hover/goto resolve through
        // the source map), but they carry no execution context: statement-level
        // `#Если` narrowing never saw them, so an environment verdict from
        // this sweep would double or contradict the one issued during the
        // walk. An empty body mask disables every environment check.
        let walk_env =
            std::mem::replace(&mut self.body_env, hir_def::execution_env::EnvFlags::EMPTY);
        let expr_ids: Vec<ExprId> = self.body.exprs_iter().map(|(id, _)| id).collect();
        for expr_id in expr_ids {
            self.infer_expr(expr_id);
        }
        self.body_env = walk_env;
        if check_definite_init {
            self.check_definite_init();
        }

        debug!(
            "inferred {} expression types, {} var types, {} diagnostics",
            self.expr_types.len(),
            self.var_types.len(),
            self.diagnostics.len()
        );
    }

    /// Sound fast path for [`infer_owner_for_notify`]: resolves static callback
    /// constructors directly without running [`Self::infer_all`] whenever every
    /// candidate has a single constructor overload (or syntax fallback) and every
    /// receiver argument is a bare name that cannot be bound, assigned, or written
    /// by any statement in this body.
    ///
    /// Returns `false` (leaving `self` untouched) whenever any candidate needs
    /// full-body flow/type inference (dynamic array constructors, non-bare
    /// receivers, local/parameter/assigned receivers, recovered expressions, or
    /// multi-overload constructors).
    fn try_infer_notify_candidates_fast(&mut self, candidate_exprs: &[ExprId]) -> bool {
        if candidate_exprs.is_empty() {
            return false;
        }
        let wanted: FxHashSet<ExprId> = candidate_exprs.iter().copied().collect();
        let mut enclosing: FxHashMap<ExprId, StmtId> = FxHashMap::default();
        find_enclosing_stmts_for_targets(
            &self.body,
            self.body.body_stmts_typed(),
            &wanted,
            &mut enclosing,
        );

        let platform = bsl_platform::PlatformDataInner::instance();
        let mut prepared = Vec::with_capacity(candidate_exprs.len());
        let mut property_out_targets: Option<FxHashSet<NormName>> = None;
        let mut needs_doc_params = false;

        for &ctor_expr in candidate_exprs {
            if self.body.is_recovered(ctor_expr) {
                return false;
            }
            let Some(&enclosing_stmt) = enclosing.get(&ctor_expr) else {
                return false;
            };
            let Expr::New { type_name: Some(name), args } = self.body.expr(ctor_expr) else {
                return false;
            };
            let name = name.clone();
            let args: Vec<ExprIdx> = args.to_vec();
            let platform_type = platform.get_type(name.as_str());
            let environment = platform_type.map_or(hir_def::execution_env::EnvFlags::ALL, |pt| {
                hir_def::execution_env::EnvFlags::from_platform_context(pt.context.as_ref())
            });

            let ctors = platform.get_constructors(name.as_str());
            let (binding, slots) = if !ctors.is_empty() {
                let Ok(mut candidates) =
                    builtin::candidates::constructor_candidates(self.db, &ctors, environment)
                else {
                    return false;
                };
                let min_platform = self.effective_min_platform();
                if let Some(minimum) = min_platform {
                    candidates.lower_to_platform(minimum);
                }
                // With a single constructor overload, `callback_arguments_for_binding_with_budget`
                // accepts `Unique` and `Rejected(Type)` identically and only rejects `Arity` /
                // `NoCandidates` — so unknown argument types yield the exact same binding verdict.
                if candidates.as_slice().len() != 1 {
                    return false;
                }
                let arg_ids: Vec<ExprId> = args.iter().copied().map(ExprId::from_idx).collect();
                let unknown = self.db.unknown();
                let argument_types = vec![unknown; arg_ids.len()];
                let projection =
                    crate::call_binding::resolve_binding(self.db, candidates, &argument_types);
                let slots =
                    bsl_platform::callback_description_slots_for_parameters(&ctors[0].parameters)
                        .unwrap_or_else(bsl_platform::bundled_callback_description_slots);
                let binding = CallArgBinding {
                    owner: self.owner,
                    call_expr: ctor_expr,
                    args: arg_ids,
                    candidate: projection.semantic,
                    in_dead_branch: !self.body_stmt_scopes.contains_key(&enclosing_stmt),
                    min_platform,
                };
                (Some(binding), slots)
            } else {
                (None, bsl_platform::bundled_callback_description_slots())
            };

            let mut receivers = Vec::with_capacity(2);
            for slot_idx in [slots.receiver, slots.error_receiver] {
                let Some(&arg_idx) = args.get(slot_idx) else { continue };
                let recv_expr_id = ExprId::from_idx(arg_idx);
                let Expr::Path(recv_name) = self.body.expr(recv_expr_id) else {
                    return false;
                };
                let flow_key = NormName::intern(recv_name.as_str());
                if self.body_binding_stmts.contains_key(&flow_key)
                    || self.assignment_target_names.contains(&flow_key)
                    || self.body_assignment_stmts.contains_key(&flow_key)
                {
                    return false;
                }
                if self.body_declares_binding(recv_name) {
                    let is_param = self.body.params().any(|binding| {
                        NormName::intern(self.body.binding(binding).name.as_str()) == flow_key
                    });
                    if !is_param {
                        return false;
                    }
                    let outs = property_out_targets
                        .get_or_insert_with(|| collect_property_out_targets(&self.body));
                    if outs.contains(&flow_key) {
                        return false;
                    }
                    needs_doc_params = true;
                } else if !is_self_name(&recv_name.as_str().fold_lower()) {
                    let outs = property_out_targets
                        .get_or_insert_with(|| collect_property_out_targets(&self.body));
                    if outs.contains(&flow_key) {
                        return false;
                    }
                }
                receivers.push((recv_expr_id, recv_name.clone()));
            }

            prepared.push((ctor_expr, enclosing_stmt, name, environment, binding, receivers));
        }

        // All candidates qualified — commit exact `dead_stmts`, constructor environments,
        // call bindings, and bare receiver resolutions.
        if needs_doc_params {
            self.seed_documented_structure_parameters();
        }
        collect_dead_stmts_in_order(
            &self.body,
            self.body.body_stmts_typed(),
            &self.body_stmt_scopes,
            &mut self.dead_stmts,
        );

        let orig_body_env = self.body_env;
        let orig_possible_env = self.possible_env;
        let orig_in_dead_branch = self.in_dead_branch;

        for (ctor_expr, enclosing_stmt, name, environment, binding, receivers) in prepared {
            if let Some(scope) = self.body_stmt_scopes.get(&enclosing_stmt).copied() {
                self.body_env = scope.definite;
                self.possible_env =
                    scope.possible.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY);
                self.in_dead_branch = false;
            } else {
                self.body_env = hir_def::execution_env::EnvFlags::EMPTY;
                self.possible_env = hir_def::execution_env::EnvFlags::EMPTY;
                self.in_dead_branch = true;
            }
            self.record_notify_constructor_environment(ctor_expr, name.as_str(), environment);
            if let Some(binding) = binding {
                self.call_arg_bindings.push(binding);
            }
            for (recv_expr_id, recv_name) in receivers {
                let resolution =
                    self.resolve_bare_name(&recv_name, recv_expr_id, BareNameUse::ReadValue);
                match &resolution {
                    BareNameResolution::Resolved { ty, origin, .. } => {
                        self.bare_name_resolutions.insert(recv_expr_id, (*origin, *ty));
                    }
                    BareNameResolution::Indeterminate { .. } => {
                        self.indeterminate_bare_reads.insert(recv_expr_id);
                    }
                    BareNameResolution::Absent => {}
                }
            }
        }

        self.body_env = orig_body_env;
        self.possible_env = orig_possible_env;
        self.in_dead_branch = orig_in_dead_branch;
        true
    }

    fn check_platform_property_assignment(
        &mut self,
        value: ExprId,
        expected: TypeId,
        actual: TypeId,
    ) {
        if self.in_uncompiled_branch || self.in_dead_branch {
            return;
        }
        if !crate::subtype::is_assignable(self.db, actual, expected)
            && !crate::subtype::is_form_item_choice(self.db, actual, expected)
        {
            self.push_inference_diagnostic(InferenceDiagnostic::PropertyAssignmentTypeMismatch {
                expr: value,
                expected,
                actual,
            });
        }
    }

    fn infer_stmts(&mut self, stmts: &[StmtIdx]) {
        for &stmt_idx in stmts {
            self.infer_stmt(stmt_idx);
        }
    }

    fn infer_stmt(&mut self, stmt_idx: StmtIdx) {
        if self.in_uncompiled_branch {
            self.uncompiled_stmts.push(StmtId::from_idx(stmt_idx));
        }
        if self.in_dead_branch {
            self.dead_stmts.push(StmtId::from_idx(stmt_idx));
        }
        let stmt = self.body.stmt_idx(stmt_idx).clone();
        match &stmt {
            Stmt::Assign { target, value } => {
                let value_ty = self.infer_expr(ExprId::from_idx(*value));
                let target_id = ExprId::from_idx(*target);
                let mut infer_target = true;
                let mut reset_after_target = None;

                let target_expr = self.body.expr_idx(*target).clone();
                match &target_expr {
                    Expr::Path(name) => {
                        let resolver = self.get_resolver();
                        let resolved_name = resolver.resolve_name(self.db, name);
                        let existing_module_variable = matches!(
                            resolved_name,
                            Some(hir_def::resolver::Resolution::Variable(_))
                        );
                        let user_shadows = matches!(
                            resolved_name,
                            Some(hir_def::resolver::Resolution::Method(_))
                                | Some(hir_def::resolver::Resolution::Variable(_))
                        ) || self.body_declares_binding(name);
                        let form_self_resolution = if user_shadows
                            || self.in_method_without_form_context()
                        {
                            None
                        } else {
                            crate::form_self::resolve_form_self_property(self.db, &resolver, name)
                        };
                        let unwritable =
                            crate::platform_global_lookup::unassignable_global_property(
                                name,
                                self.body_env,
                            )
                            .filter(|_| !self.manager_collection_shadowed(name));
                        let unheld_collection = bsl_metadata::MdoType::from_plural(name.as_str())
                            .filter(|mdo| mdo.manager_type_prefix().is_some())
                            .filter(|_| unwritable.is_some());
                        match form_self_resolution {
                            Some(prop) => {
                                if prop.is_readonly {
                                    self.rejected_assignment_targets.insert(target_id);
                                    let form_ty = self.db.platform_object(
                                        crate::form_self::FORM_TYPE_NAME.to_string(),
                                    );
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                            lhs: ExprId::from_idx(*target),
                                            receiver_ty: form_ty,
                                            field_name: name.clone(),
                                        },
                                    );
                                } else {
                                    self.check_platform_property_assignment(
                                        ExprId::from_idx(*value),
                                        prop.return_ty,
                                        value_ty,
                                    );
                                }
                            }
                            None if existing_module_variable => {}
                            // The platform refuses a write to a Global-context property it
                            // defines in every environment of this body and declares no local;
                            // where the name is missing from an environment it IS a plain
                            // local, so that case falls through to the implicit-local arm.
                            None if unwritable.is_some() => {
                                self.rejected_assignment_targets.insert(target_id);
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::GlobalPropertyNotWritable {
                                        lhs: target_id,
                                        name: name.clone(),
                                    },
                                );
                                if let Some(mdo) = unheld_collection {
                                    let collection = self.db.manager_collection(mdo);
                                    self.expr_types.insert(target_id, collection);
                                } else if let Some(value_type) =
                                    unwritable.and_then(|symbol| symbol.value_type.as_deref())
                                {
                                    let ty = self.db.platform_object(value_type.to_string());
                                    self.expr_types.insert(target_id, ty);
                                }
                                infer_target = false;
                            }
                            None => {
                                let key = name.as_str().fold_lower();
                                let norm_key = NormName::intern(name.as_str());
                                self.assigned_var_names.insert(norm_key);
                                let unknown = self.db.unknown();
                                self.implicit_locals
                                    .entry(key.clone())
                                    .and_modify(|info| {
                                        info.assignments.push(ImplicitLocalAssignment {
                                            target: target_id,
                                            ty: value_ty,
                                        });
                                        if info.ty == unknown && value_ty != unknown {
                                            info.ty = value_ty;
                                        }
                                    })
                                    .or_insert_with(|| ImplicitLocalInfo {
                                        name: name.clone(),
                                        first_assignment: target_id,
                                        ty: value_ty,
                                        assignments: vec![ImplicitLocalAssignment {
                                            target: target_id,
                                            ty: value_ty,
                                        }],
                                    });
                                if self.is_unknown(value_ty) {
                                    reset_after_target = Some(norm_key);
                                } else {
                                    self.record_local_type(norm_key, value_ty);
                                }
                            }
                        }
                    }
                    Expr::Field { base, field } => {
                        let base_ty = self.infer_expr(ExprId::from_idx(*base));
                        let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                            self.db,
                            self.context_file_id,
                        );
                        let resolver = self.get_resolver();
                        if let Some(info) = crate::form_items::lookup_form_item_field(
                            self.db, &resolver, base_ty, field,
                        )
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        }) {
                            if matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) {
                                self.check_min_platform_type_member(
                                    target_id, base_ty, field, true,
                                );
                            }
                            if info.is_readonly {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                        lhs: target_id,
                                        receiver_ty: base_ty,
                                        field_name: field.clone(),
                                    },
                                );
                            }
                            if !info.is_readonly
                                && matches!(
                                    info.origin,
                                    crate::field_enum::FieldOrigin::PlatformProperty { .. }
                                )
                            {
                                self.check_platform_property_assignment(
                                    ExprId::from_idx(*value),
                                    info.ty,
                                    value_ty,
                                );
                            }
                            self.expr_types.insert(target_id, info.ty);
                            infer_target = false;
                        } else if let Some(info) = crate::field_lookup::lookup_field(
                            self.db,
                            &obj_resolver,
                            base_ty,
                            field,
                        )
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        }) {
                            self.push_deprecated_platform_member_diagnostic(
                                target_id, base_ty, field, true,
                            );
                            if let crate::field_enum::FieldOrigin::PlatformProperty { env } =
                                info.origin
                            {
                                self.check_member_env(
                                    target_id,
                                    field,
                                    env,
                                    EnvMemberKind::Property,
                                );
                                self.check_min_platform_type_member(
                                    target_id, base_ty, field, true,
                                );
                                self.check_compat_mode_type_member(target_id, base_ty, field);
                            }
                            if info.is_readonly {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::ReadOnlyPropertyAssignment {
                                        lhs: target_id,
                                        receiver_ty: base_ty,
                                        field_name: field.clone(),
                                    },
                                );
                            }
                            if !info.is_readonly
                                && matches!(
                                    info.origin,
                                    crate::field_enum::FieldOrigin::PlatformProperty { .. }
                                )
                            {
                                self.check_platform_property_assignment(
                                    ExprId::from_idx(*value),
                                    info.ty,
                                    value_ty,
                                );
                            }
                            self.expr_types.insert(target_id, info.ty);
                            infer_target = false;
                        }
                    }
                    _ => {}
                }

                if infer_target {
                    if matches!(target_expr, Expr::Path(_)) {
                        self.assignment_targets.insert(target_id);
                    }
                    self.infer_expr(target_id);
                }
                // The target itself keeps the type the local had before this write: it is
                // the slot being written, and completion takes the expected type of the
                // right-hand side from it (`Сумма = <incomplete>`). Reads after the write
                // see the reset.
                if let Some(name) = reset_after_target {
                    self.reset_local_type(name);
                }
            }

            Stmt::Expr(expr_idx) => {
                self.infer_expr(ExprId::from_idx(*expr_idx));
            }

            Stmt::If(if_stmt) => {
                self.infer_if_stmt(if_stmt);
            }

            Stmt::PreprocIf(preproc) => {
                // Availability checks inside a branch see only the
                // environments its condition compiles for; nesting works
                // because each frame restores its own parent mask.
                // Unknown conditions may leave an environment in several
                // branches, but each branch still has to admit it.
                let parent = self.body_env;
                let parent_possible = self.possible_env;
                let parent_st = self.possible_server_true;
                let parent_sf = self.possible_server_false;
                let parent_uncompiled = self.in_uncompiled_branch;
                let parent_dead = self.in_dead_branch;
                let parent_dead_mode = self.in_dead_mode;
                let mut cursor = PreprocBranchCursor::new(
                    parent,
                    parent_possible,
                    parent_st,
                    parent_sf,
                    parent_dead,
                    parent_dead_mode,
                );
                let enter = |this: &mut Self, state: PreprocBranchState| {
                    this.body_env = state.definite;
                    this.possible_env = state.possible;
                    this.possible_server_true = state.server_true;
                    this.possible_server_false = state.server_false;
                    this.in_uncompiled_branch = parent_uncompiled || state.definite.is_empty();
                    this.in_dead_branch = state.in_dead_branch;
                    this.in_dead_mode = state.in_dead_mode;
                };
                enter(self, cursor.enter_in_mode(Some(&preproc.condition), None));
                self.infer_stmts(&preproc.then_branch);
                for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    enter(self, cursor.enter_in_mode(preproc.elsif_conditions.get(idx), None));
                    self.infer_stmts(branch);
                }
                if let Some(else_branch) = &preproc.else_branch {
                    enter(self, cursor.enter_else());
                    self.infer_stmts(else_branch);
                }
                self.body_env = parent;
                self.possible_env = parent_possible;
                self.possible_server_true = parent_st;
                self.possible_server_false = parent_sf;
                self.in_uncompiled_branch = parent_uncompiled;
                self.in_dead_branch = parent_dead;
                self.in_dead_mode = parent_dead_mode;
            }

            Stmt::While { condition, body } => {
                self.infer_expr(ExprId::from_idx(*condition));
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::For { var, from, to, body } => {
                self.infer_expr(ExprId::from_idx(*from));
                self.infer_expr(ExprId::from_idx(*to));
                let var_name = NormName::intern(self.body.binding_idx(*var).name.as_str());
                let number = self.db.number(None, None);
                self.record_local_type(var_name, number);
                self.binding_types.insert(BindingId::from_idx(*var), number);
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::ForEach { var, collection, body } => {
                let collection = ExprId::from_idx(*collection);
                let coll_ty = self.infer_expr(collection);
                let var_name = NormName::intern(self.body.binding_idx(*var).name.as_str());
                match self
                    .register_records_element_ty(collection, coll_ty)
                    .or_else(|| crate::iteration_lookup::resolve_iter_element_ty(self.db, coll_ty))
                    .filter(|elem_ty| !self.is_unknown(*elem_ty))
                {
                    Some(elem_ty) => {
                        self.record_local_type(var_name, elem_ty);
                        self.binding_types.insert(BindingId::from_idx(*var), elem_ty);
                    }
                    // The loop rebinds the name even when the element is unknown, so a type
                    // left by an earlier loop or assignment of the same name is stale here.
                    None => self.reset_local_type(var_name),
                }
                self.loop_depth += 1;
                self.infer_stmts(body);
                self.loop_depth -= 1;
            }

            Stmt::Try { body, except } => {
                self.infer_stmts(body);
                self.infer_stmts(except);
            }

            Stmt::Return { value } => {
                if let Some(expr_idx) = value {
                    let expr_id = ExprId::from_idx(*expr_idx);
                    self.infer_expr(expr_id);
                    self.return_expr_ids.push(expr_id);
                }
            }

            Stmt::Raise { value } => {
                if let Some(expr_idx) = value {
                    self.infer_expr(ExprId::from_idx(*expr_idx));
                }
            }

            Stmt::Execute { expr } => {
                self.infer_expr(ExprId::from_idx(*expr));
            }

            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.infer_expr(ExprId::from_idx(*event));
                self.infer_expr(ExprId::from_idx(*handler));
            }

            Stmt::VarDecl { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
    }

    fn try_synthesise_query_projections(&self, args: &[ExprIdx]) -> Arc<[Option<Arc<Projection>>]> {
        let Some(arg_idx) = args.first().copied() else {
            return Arc::from([]);
        };
        let arg_id = ExprId::from_idx(arg_idx);
        if !matches!(self.body.expr(arg_id), Expr::Literal(Literal::String(_))) {
            return Arc::from([]);
        }
        let Some(pkg) =
            hir_def::sdbl_package_for(self.db, self.context_file_id, self.owner, arg_id)
        else {
            return Arc::from([]);
        };
        crate::sdbl_bridge::package_to_projections(self.db, &pkg).into()
    }

    fn infer_expr(&mut self, expr_id: ExprId) -> TypeId {
        if let Some(ty) = self.expr_types.get(&expr_id) {
            return *ty;
        }

        let expr = self.body.expr(expr_id).clone();
        trace!("inferring expr {:?}: {:?}", expr_id, expr);

        let ty = match &expr {
            Expr::Missing => self.db.unknown(),

            Expr::Literal(lit) => self.infer_literal(lit),

            Expr::Path(name) => self.infer_path_name(name, expr_id),

            Expr::BinaryOp { lhs, rhs, op } => {
                self.infer_binary_op(ExprId::from_idx(*lhs), ExprId::from_idx(*rhs), *op)
            }

            Expr::UnaryOp { expr, op } => self.infer_unary_op(ExprId::from_idx(*expr), *op),

            Expr::Ternary { condition, then_expr, else_expr } => {
                self.infer_expr(ExprId::from_idx(*condition));
                let then_ty = self.infer_expr(ExprId::from_idx(*then_expr));
                let else_ty = self.infer_expr(ExprId::from_idx(*else_expr));

                if then_ty == else_ty {
                    then_ty
                } else {
                    let joined = self.db.forget_described(then_ty);
                    if joined == self.db.forget_described(else_ty) {
                        joined
                    } else {
                        self.db.unknown()
                    }
                }
            }

            Expr::Call { callee, args } => {
                self.note_query_call_site(expr_id);
                let converted_args: Vec<ExprId> =
                    args.iter().map(|&arg| ExprId::from_idx(arg)).collect();
                self.infer_call(expr_id, ExprId::from_idx(*callee), &converted_args)
            }

            Expr::MethodCall { receiver, method, args } => {
                self.note_query_call_site(expr_id);
                let receiver_ty = self.infer_expr(ExprId::from_idx(*receiver));
                for &arg in args.iter() {
                    self.infer_expr(ExprId::from_idx(arg));
                }

                match (!self.is_platform_member_removed(receiver_ty, method, false))
                    .then(|| crate::method_lookup::lookup_method(self.db, receiver_ty, method))
                    .flatten()
                {
                    Some(info) => {
                        self.check_member_env(expr_id, method, info.env, EnvMemberKind::Method);
                        self.check_min_platform_type_member(expr_id, receiver_ty, method, false);
                        info.return_ty
                    }
                    None => self.db.unknown(),
                }
            }

            Expr::Index { base, index } => {
                let base_ty = self.infer_expr(ExprId::from_idx(*base));
                self.infer_expr(ExprId::from_idx(*index));

                let base_kind = self.db.lookup_type(base_ty);
                match base_kind {
                    TypeKind::Array(facet) => facet.element.unwrap_or_else(|| self.db.unknown()),
                    TypeKind::QueryBatchResult { per_query } => {
                        let index_expr = self.body.expr(ExprId::from_idx(*index));
                        let projection = const_eval_literal_index(index_expr)
                            .and_then(|i| per_query.get(i).cloned())
                            .flatten();
                        self.db.query_result(projection, ProjectionSource::Unknown)
                    }
                    _ => self.db.unknown(),
                }
            }

            Expr::Field { base, field } => {
                let base_ty = self.infer_expr(ExprId::from_idx(*base));
                let base_ty = crate::method_resolution::data_object_or_empty(self.db, base_ty)
                    .unwrap_or(base_ty);

                let resolver = self.get_resolver();
                let obj_resolver =
                    crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
                let form_attribute =
                    self.form_self_receiver_name(ExprId::from_idx(*base)).and_then(|_| {
                        crate::form_attr::resolve_form_attribute(self.db, &resolver, field)
                    });
                if let Some(ty) = form_attribute {
                    ty
                } else if let Some(info) =
                    crate::form_items::lookup_form_item_field(self.db, &resolver, base_ty, field)
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        })
                {
                    if matches!(
                        info.origin,
                        crate::field_enum::FieldOrigin::PlatformProperty { .. }
                    ) {
                        self.check_min_platform_type_member(expr_id, base_ty, field, true);
                    }
                    info.ty
                } else if let Some(info) =
                    crate::field_lookup::lookup_field(self.db, &obj_resolver, base_ty, field)
                        .filter(|info| {
                            !matches!(
                                info.origin,
                                crate::field_enum::FieldOrigin::PlatformProperty { .. }
                            ) || !self.is_platform_member_removed(base_ty, field, true)
                        })
                {
                    if self.loop_depth > 0 && self.is_object_reference(base_ty) {
                        let predefined = match self.body.expr(ExprId::from_idx(*base)) {
                            Expr::Field { base, .. } => {
                                self.expr_types.get(&ExprId::from_idx(*base)).is_some_and(|ty| {
                                    matches!(self.db.lookup_type(*ty), TypeKind::ObjectManager(_))
                                })
                            }
                            _ => false,
                        };
                        if !predefined {
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::ImplicitDatabaseRead {
                                    expr: expr_id,
                                    kind: ImplicitDatabaseReadKind::RefAttribute {
                                        field: field.clone(),
                                    },
                                },
                            );
                        }
                    }
                    self.push_deprecated_platform_member_diagnostic(expr_id, base_ty, field, true);
                    if let crate::field_enum::FieldOrigin::PlatformProperty { env } = info.origin {
                        self.check_member_env(expr_id, field, env, EnvMemberKind::Property);
                        self.check_min_platform_type_member(expr_id, base_ty, field, true);
                        self.check_compat_mode_type_member(expr_id, base_ty, field);
                    }
                    info.ty
                } else if let Some(info) = crate::manager_lookup::lookup_manager_field(
                    self.db,
                    &obj_resolver,
                    base_ty,
                    field,
                ) {
                    info.ty
                } else if let Some(info) = crate::form_attr::lookup_form_additional_column(
                    self.db, &resolver, base_ty, field,
                ) {
                    info.ty
                } else {
                    let base_kind = self.db.lookup_type(base_ty);
                    // A metadata collection is as closed a receiver as an object: its
                    // members are exactly the configuration's objects of that kind, so a
                    // miss is a real defect and not an unknown shape. Reporting it here is
                    // what keeps `Справочники.НетТакого.Метод()` from going silent now that
                    // the chain is no longer folded into one node.
                    //
                    // A name the author has not finished writing (`Справочники.`) is not a
                    // miss: lowering keeps the incomplete field as the missing placeholder,
                    // and accusing the configuration on every keystroke would be noise.
                    //
                    // An object a common attribute may reach without the reader being able
                    // to say so has an open field set, and a miss on it proves nothing.
                    // A platform type is as closed a receiver as a metadata
                    // collection where the curated overlays attest that the
                    // extract lists its whole member surface: a miss is then a
                    // defect of the checked code, not a gap in the corpus. The
                    // attestation holds for one type at a known platform
                    // release, so anything less — a corpus older than the
                    // attested release, a corpus of unknown version — keeps the
                    // receiver open, and so does a homonym, whose namesake may
                    // well own the name. Like a metadata description, the
                    // receiver must hold such a type on every path reaching the
                    // read, not only on the one the walk saw last.
                    let base_id = ExprId::from_idx(*base);
                    let closed_platform_object = self
                        .is_closed_platform_object(base_ty, MemberSurface::Fields)
                        && self.platform_field_miss_holds_on_every_path(base_id, field);
                    // A metadata object read through a local is typed by the local's textually
                    // latest write; after `Если … ИначеЕсли` another branch may have written an
                    // object of another kind that owns the field, so the miss must hold for
                    // every write reaching the read.
                    let closed_metadata_object = match base_kind {
                        TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. } => {
                            self.metadata_miss_holds_on_every_write(base_id, field)
                        }
                        _ => true,
                    };
                    let metadata_receiver =
                        matches!(base_kind, TypeKind::MetadataRef(_) | TypeKind::ThisObject { .. })
                            || (matches!(base_kind, TypeKind::ManagerCollection(_))
                                && self.db.file_has_visible_config(self.context_file_id));
                    let closed_receiver = (metadata_receiver
                        && !crate::field_enum::metadata_fields_open(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        )
                        && closed_metadata_object)
                        || matches!(base_kind, TypeKind::Structure(facet) if facet.closed)
                        || crate::manager_lookup::manager_members_closed(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        )
                        || (crate::field_lookup::is_record_manager_form_data(self.db, base_ty)
                            && !crate::field_enum::metadata_fields_open(
                                self.db,
                                &obj_resolver,
                                crate::field_lookup::project_form_data_for_fields_id(
                                    self.db, base_ty,
                                )
                                .unwrap_or(base_ty),
                            ))
                        || closed_platform_object;
                    // `Метаданные.Справочники` is closed on the same grounds as the manager
                    // collection, but only where the configuration is visible: an external
                    // processor or a loose module names objects of a configuration this
                    // file cannot see, and there a miss proves nothing.
                    let closed_metadata_collection =
                        matches!(base_kind, TypeKind::MetadataObjectCollection(_))
                            && self.db.file_has_visible_config(self.context_file_id);
                    // A metadata-description object (`Метаданные.Справочники.X`) is closed by the
                    // platform, not by the configuration — its members are the same for every catalog.
                    // The receiver is closed only when it holds such a description lacking the member
                    // on every path reaching this read: the walk types a local by its textually latest
                    // write, so after `Если … Иначе` or around a loop back-edge it can name one path's
                    // kind while another path holds `Метаданные[Вид][Имя]`, and a chain or a loop
                    // element read through that local inherits the one path.
                    let closed_description =
                        crate::field_lookup::is_closed_metadata_description(self.db, base_ty)
                            && self.description_miss_holds_on_every_path(base_id, field);
                    // The attribute collection of a described object lists exactly the
                    // attributes the configuration declares for it. As with the
                    // description itself, the receiver must be such a collection on every
                    // path reaching the read.
                    let closed_attribute_collection =
                        crate::field_lookup::is_checked_attribute_collection(
                            self.db,
                            &obj_resolver,
                            base_ty,
                        ) && self.attribute_miss_holds_on_every_path(base_id, field);
                    // An ordinary form's controls are exactly the ones its dialog lists,
                    // unless the module adds controls or lets other code at the form.
                    let closed_ordinary_controls =
                        crate::form_items::is_ordinary_controls_collection_ty(self.db, base_ty)
                            && crate::form_items::ordinary_controls_closed(self.db, &resolver);
                    // A managed form's items are the ones its `Form.xml` describes, unless
                    // the module changes the set itself or the platform generates the item:
                    // a command placed into a command bar or a context menu becomes an item
                    // the dump never lists.
                    let closed_managed_items = crate::form_items::is_form_items_collection_ty(self.db, base_ty)
                            && crate::form_items::managed_form_items_closed(self.db, &resolver)
                            && !crate::form_items::may_be_generated_item_name(
                                self.db, &resolver, field,
                            )
                            // The splice is inferred against the base form, which does not
                            // list items the extension's own Form.xml adds.
                            && !self.extension_form_lists_item(field);
                    if !field.is_missing()
                        && (closed_receiver
                            || closed_metadata_collection
                            || closed_description
                            || closed_attribute_collection
                            || closed_ordinary_controls
                            || closed_managed_items)
                        && !self.receiver_may_hold_open_result(base_id)
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedField {
                            expr: expr_id,
                            receiver_ty: base_ty,
                            field_name: field.clone(),
                        });
                    }
                    self.db.unknown()
                }
            }

            Expr::New { type_name, args } => {
                for &arg in args.iter() {
                    self.infer_expr(ExprId::from_idx(arg));
                }

                // `Новый("X")` / `Новый(Тип("X"))`: имя типа приходит значением.
                // Список аргументов у этой формы — `(<Тип>, <МассивПараметров>)`,
                // то есть НЕ позиционные аргументы конструктора, поэтому ниже она
                // не участвует ни в привязке к перегрузкам, ни в синтезе проекций
                // запроса — иначе имя типа было бы разобрано как первый параметр.
                let body = Arc::clone(&self.body);
                let dynamic_name = match (type_name, args.first()) {
                    (None, Some(&first)) => self.constructed_type_name(&body, first),
                    _ => None,
                };
                if let Some(name) = type_name {
                    let is_type_description = matches!(
                        name.as_str().fold_lower().as_str(),
                        "описаниетипов" | "typedescription"
                    );
                    if is_type_description {
                        let arg_ids: Vec<ExprId> =
                            args.iter().copied().map(ExprId::from_idx).collect();
                        self.check_type_description_arguments(&arg_ids);
                    }
                    let platform = bsl_platform::PlatformDataInner::instance();
                    let platform_type = platform.get_type(name.as_str());
                    let environment = platform_type.map_or(
                        hir_def::execution_env::EnvFlags::ALL,
                        |platform_type| {
                            hir_def::execution_env::EnvFlags::from_platform_context(
                                platform_type.context.as_ref(),
                            )
                        },
                    );
                    self.record_notify_constructor_environment(expr_id, name.as_str(), environment);
                    if !platform.is_ambiguous_type_name(name.as_str()) && platform_type.is_some() {
                        self.check_member_env(expr_id, name, environment, EnvMemberKind::Type);
                        self.check_min_platform(expr_id, name, || {
                            crate::min_platform::constructed_type(name.as_str())
                        });
                    }
                    self.check_unknown_constructed_type(expr_id, name);
                    let ctors = platform.get_constructors(name.as_str());
                    if !ctors.is_empty() {
                        if let Ok(mut candidates) = builtin::candidates::constructor_candidates(
                            self.db,
                            &ctors,
                            environment,
                        ) {
                            if is_type_description {
                                self.accept_type_list_as_source_description(&mut candidates, args);
                            }
                            let min_platform = self.effective_min_platform();
                            if let Some(minimum) = min_platform {
                                candidates.lower_to_platform(minimum);
                            }
                            let arg_ids: Vec<ExprId> =
                                args.iter().copied().map(ExprId::from_idx).collect();
                            let argument_types = arg_ids
                                .iter()
                                .map(|arg| {
                                    self.expr_types
                                        .get(arg)
                                        .copied()
                                        .unwrap_or_else(|| self.db.unknown())
                                })
                                .collect::<Vec<_>>();
                            let projection = crate::call_binding::resolve_binding(
                                self.db,
                                candidates,
                                &argument_types,
                            );
                            if !self.body.is_recovered(expr_id) {
                                self.call_arg_bindings.push(CallArgBinding {
                                    owner: self.owner,
                                    call_expr: expr_id,
                                    args: arg_ids,
                                    candidate: projection.semantic,
                                    in_dead_branch: self.in_dead_branch,
                                    min_platform,
                                });
                            }
                        }
                    }
                }

                if let Some(raw) = dynamic_name {
                    self.check_constructed_type_env(expr_id, raw);
                }

                // Обе формы обязаны сходиться на одном типе, иначе `Новый Запрос`
                // и `Новый("Запрос")` начали бы конфликтовать между собой.
                let ctor_name = type_name.as_ref().map(Name::as_str).or(dynamic_name);
                let is_query_ctor =
                    ctor_name.is_some_and(crate::metadata_symbol::is_query_constructor_name);
                if is_query_ctor {
                    let projections = match type_name {
                        Some(_) => self.try_synthesise_query_projections(args),
                        None => Arc::from([]),
                    };
                    self.db.query(projections.iter().cloned().collect())
                } else {
                    match (type_name, dynamic_name) {
                        (Some(name), _) => {
                            TyLoweringContext::new().lower_bare_name_id(self.db, name)
                        }
                        (None, Some(raw)) => {
                            crate::lower::type_string::lower_constructed_type_name_typeid(
                                self.db, raw,
                            )
                        }
                        (None, None) => self.db.unknown(),
                    }
                }
            }

            Expr::Array(elements) => {
                for &elem in elements.iter() {
                    self.infer_expr(ExprId::from_idx(elem));
                }

                self.db.array(None)
            }

            Expr::Await { expr } => self.infer_expr(ExprId::from_idx(*expr)),
        };

        if let Some((receiver, output, key)) =
            crate::structure_keys::property_out_arg(&self.body, expr_id.to_idx())
        {
            let output = output.clone();
            let receiver_ty =
                self.expr_types.get(&receiver).copied().unwrap_or_else(|| self.db.unknown());
            let receiver_kind = self.db.lookup_type(receiver_ty);
            let value = match &receiver_kind {
                TypeKind::Structure(facet) if facet.closed => key
                    .and_then(|key| crate::structure_keys::structure_projection_field(facet, key)),
                _ => None,
            };
            if matches!(receiver_kind, TypeKind::Structure(_) | TypeKind::Unknown | TypeKind::Any)
                && (self.body_declares_binding(&output) || !self.owned_outside_body(&output))
            {
                let output = NormName::intern(output.as_str());
                match value.filter(|value| !self.is_unknown(*value)) {
                    Some(value) => self.record_local_type(output, value),
                    None => self.reset_local_type(output),
                }
            }
        }
        self.expr_types.insert(expr_id, ty);
        ty
    }

    fn infer_path_name(&mut self, name: &hir_def::Name, expr_id: ExprId) -> TypeId {
        let usage = if self.assignment_targets.contains(&expr_id) {
            BareNameUse::AssignmentTarget
        } else {
            BareNameUse::ReadValue
        };
        let resolution = self.resolve_bare_name(name, expr_id, usage);
        if usage == BareNameUse::AssignmentTarget {
            let ownership = match &resolution {
                BareNameResolution::Indeterminate { gaps }
                    if !self.implicit_self_surface_has_bare_fields()
                        || !gaps.contains(&BareNameGap::MissingImplicitReceiverSurface) =>
                {
                    BareNameResolution::Resolved {
                        ty: self.db.unknown(),
                        origin: BareNameOrigin::FlowLocal,
                        availability: hir_def::execution_env::EnvFlags::ALL,
                    }
                }
                _ => resolution.clone(),
            };
            self.assignment_target_resolutions.insert(expr_id, ownership);
        }
        if usage == BareNameUse::ReadValue {
            match &resolution {
                BareNameResolution::Resolved { ty, origin, .. } => {
                    self.bare_name_resolutions.insert(expr_id, (*origin, *ty));
                }
                BareNameResolution::Indeterminate { .. } => {
                    self.indeterminate_bare_reads.insert(expr_id);
                }
                BareNameResolution::Absent => {}
            }
        }
        if usage == BareNameUse::ReadValue
            && !self.in_dead_branch
            && matches!(
                resolution,
                BareNameResolution::Resolved {
                    origin: BareNameOrigin::FlowLocal | BareNameOrigin::UserBinding,
                    ..
                }
            )
        {
            self.local_reads.insert(expr_id);
        }
        let verdict = match &resolution {
            BareNameResolution::Resolved { .. } => BareNameVerdict::Resolved,
            BareNameResolution::Absent => BareNameVerdict::Absent,
            BareNameResolution::Indeterminate { .. } => BareNameVerdict::Indeterminate,
        };
        self.bare_name_verdicts.insert(expr_id, verdict);

        match resolution {
            BareNameResolution::Resolved { ty, .. } => ty,
            BareNameResolution::Absent => {
                // A bare call reads its callee as a value before the call channel
                // runs. That channel already leaves the callee undiagnosed when
                // the implicit receiver owns the method, and when the receiver
                // exists but its surface cannot be produced. Emitting
                // `UnresolvedName` here would accuse the same token, and with
                // the rule enabled the call channel defers to it. Silence only
                // on that callee, and only for the call channel's own silence.
                // The verdict stays `Absent`: the name is still not a value.
                if usage == BareNameUse::ReadValue
                    && !name.is_missing()
                    && !self.bare_callee_spared_by_call_channel(name)
                {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedName {
                        expr: expr_id,
                        name: name.clone(),
                    });
                }
                self.db.unknown()
            }
            BareNameResolution::Indeterminate { .. } => self.db.unknown(),
        }
    }

    /// `true` only while this read is the callee of a bare call and the call
    /// channel leaves that callee undiagnosed.
    fn bare_callee_spared_by_call_channel(&self, name: &hir_def::Name) -> bool {
        self.reading_bare_call_callee
            && (self.bare_module_method_exists(name)
                || is_undocumented_platform_global(name.as_str())
                || self.implicit_receiver_call_is_silent(name))
    }

    fn resolve_bare_name(
        &mut self,
        name: &hir_def::Name,
        expr_id: ExprId,
        usage: BareNameUse,
    ) -> BareNameResolution {
        use hir_def::resolver::Resolution;

        debug_assert!(matches!(usage, BareNameUse::ReadValue | BareNameUse::AssignmentTarget));
        // The lowered body retains dead source for editor features, but reads in a branch
        // nothing compiles stay indeterminate so neither name nor type diagnostics fire there.
        if usage == BareNameUse::ReadValue && self.in_dead_branch {
            return BareNameResolution::Indeterminate { gaps: Vec::new() };
        }
        let resolver = self.get_resolver();
        let found =
            |ty, origin, availability| BareNameResolution::Resolved { ty, origin, availability };
        let all_env = hir_def::execution_env::EnvFlags::ALL;

        let name_lower = name.as_str().fold_lower();
        let flow_key = NormName::intern(name.as_str());
        let resolved = resolver.resolve_name(self.db, name);
        let resolver_says_builtin = matches!(resolved, Some(Resolution::Builtin(_)));
        let hir_sig = builtin::builtin_functions().get(name.as_str());

        // A compatible local shadows self and same-named common modules throughout the body,
        // while other names retain their existing sequential type and initialization behavior.
        let ownership = self.body_owns_bare_name_at(name, expr_id, usage);
        let body_binding_shadows = ownership.body_binding_shadows;
        let scope_sensitive = ownership.scope_sensitive;
        let assigned_in_body = ownership.assigned_in_body;
        let bodywide_local = ownership.bodywide_local;
        let user_shadows =
            matches!(resolved, Some(Resolution::Method(_)) | Some(Resolution::Variable(_)))
                || resolver.resolve_module_variable(self.db, name).is_some();

        let self_name_wins = is_self_name(&name_lower)
            && !self.self_name_is_shadowed(name, &resolver, assigned_in_body);
        if self_name_wins && (name_lower == "этотобъект" || name_lower == "thisobject") {
            if let Some(owner) = crate::this_object::resolve_this_object_owner(self.db, &resolver) {
                trace!("resolved {} as ThisObject {{ owner: {:?} }}", name, owner);
                return found(
                    self.db.mk_this_object(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    ),
                    BareNameOrigin::SelfName,
                    all_env,
                );
            }
            if let Some(owner) = crate::this_object::resolve_this_manager_owner(self.db, &resolver)
            {
                trace!("resolved {} as ThisManager {{ owner: {:?} }}", name, owner);
                return found(
                    self.db.mk_this_manager(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    ),
                    BareNameOrigin::SelfName,
                    all_env,
                );
            }
            if let Some((mdo, name)) =
                crate::this_object::resolve_this_record_set_owner(self.db, &resolver)
            {
                if let Some(kind) = hir_def::ty::MetadataKind::record_set_kind_for(mdo) {
                    trace!(
                        "resolved {} as record-set MetadataRef {{ {:?}, {} }}",
                        name.as_str(),
                        kind,
                        name
                    );
                    return found(
                        self.db.metadata_ref(kind, name.as_str().to_string(), &RootConfigCtx),
                        BareNameOrigin::SelfName,
                        all_env,
                    );
                }
            }
        }
        // `ЭтаФорма` denotes the form itself just as `ЭтотОбъект` does — the
        // deprecated spelling only earns the `UsingThisForm` hint, not a worse
        // type. The platform's own `ЭтаФорма` entry belongs to the ORDINARY form
        // (`Форма`), so a managed form module finds nothing there and would end
        // up treating the receiver as an unresolved module.
        if self_name_wins && crate::this_object::is_managed_form_module(self.db, &resolver) {
            trace!("resolved {} as managed form Self", name);
            return found(
                self.db.platform_object(crate::form_self::FORM_TYPE_NAME.to_string()),
                BareNameOrigin::SelfName,
                all_env,
            );
        }
        if self_name_wins
            && matches!(name_lower.as_str(), "этотобъект" | "thisobject")
            && resolver.module_id().is_some_and(|module_id| {
                self.db.module_metadata(module_id).module_type
                    == bsl_metadata::ModuleType::CommandModule
            })
        {
            // A command module's `ЭтотОбъект` is a valid notification callback receiver,
            // but it does not expose the current module's methods as object members.
            return found(self.db.unknown(), BareNameOrigin::SelfName, all_env);
        }
        if self_name_wins && crate::this_object::form_module_metadata_missing(self.db, &resolver) {
            return found(self.db.unknown(), BareNameOrigin::SelfName, all_env);
        }

        if usage == BareNameUse::AssignmentTarget && !user_shadows && !body_binding_shadows {
            if !self.in_method_without_form_context()
                && crate::form_self::ordinary_form_surface_owns_name(self.db, &resolver, name)
            {
                return found(self.db.unknown(), BareNameOrigin::FormMember, all_env);
            }
            if let Some(ty) =
                crate::this_object_attr::resolve_this_object_member(self.db, &resolver, name)
            {
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
            if let Some(ty) =
                crate::this_object_attr::resolve_this_record_set_member(self.db, &resolver, name)
            {
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        let flow_local_candidate = bodywide_local
            && !body_binding_shadows
            && !self.assigned_var_names.contains(&flow_key)
            || (scope_sensitive && assigned_in_body)
            || (!scope_sensitive
                && (self.reset_vars.contains(&flow_key) || self.var_types.contains_key(&flow_key)));
        let assignment_receiver_surface_missing = usage == BareNameUse::AssignmentTarget
            && flow_local_candidate
            && self.implicit_self_surface_has_bare_fields()
            && (self.implicit_self_surface_is_missing(MemberSurface::Fields)
                || crate::this_object_attr::standard_member_presence_unknown(
                    self.db, &resolver, name,
                ));
        if !assignment_receiver_surface_missing {
            if bodywide_local
                && !body_binding_shadows
                && !self.assigned_var_names.contains(&flow_key)
            {
                return found(self.db.unknown(), BareNameOrigin::FlowLocal, all_env);
            }
            if scope_sensitive {
                if assigned_in_body {
                    let ty = self.flow_local_type_at(name, expr_id);
                    let ty = self.refine_flow_local_type(name, expr_id, ty);
                    return found(ty, BareNameOrigin::FlowLocal, all_env);
                }
            } else {
                if self.reset_vars.contains(&flow_key) {
                    return found(self.db.unknown(), BareNameOrigin::FlowLocal, all_env);
                }
                if let Some(ty) = self.var_types.get(&flow_key).copied() {
                    let ty = self.refine_flow_local_type(name, expr_id, ty);
                    return found(ty, BareNameOrigin::FlowLocal, all_env);
                }
            }
        }

        if user_shadows || body_binding_shadows {
            return found(self.db.unknown(), BareNameOrigin::UserBinding, all_env);
        }

        // BSL procedures/functions are not first-class values: EDT accepts
        // `СтрДлина(...)` but reports `A = СтрДлина` as an undefined variable.
        if usage == BareNameUse::AssignmentTarget && (resolver_says_builtin || hir_sig.is_some()) {
            return found(self.db.unknown(), BareNameOrigin::Builtin, all_env);
        }

        if !user_shadows && !body_binding_shadows && !self.in_method_without_form_context() {
            if let Some(resolution) =
                crate::form_self::resolve_form_self_property(self.db, &resolver, name)
            {
                trace!("resolved {} as managed-form Self property", name);
                return found(resolution.return_ty, BareNameOrigin::FormMember, all_env);
            }
        }

        if !user_shadows && !body_binding_shadows && !self.in_method_without_form_context() {
            if let Some(ty) = crate::form_attr::resolve_form_attribute(self.db, &resolver, name) {
                trace!("resolved {} as managed-form attribute", name);
                return found(ty, BareNameOrigin::FormMember, all_env);
            }
            if let Some(ty) =
                crate::form_items::resolve_ordinary_form_controls(self.db, &resolver, name)
            {
                trace!("resolved {} as the ordinary form's controls", name);
                return found(ty, BareNameOrigin::FormMember, all_env);
            }
            if crate::form_self::ordinary_form_surface_owns_name(self.db, &resolver, name) {
                trace!("resolved {} on the ordinary form's surface", name);
                return found(self.db.unknown(), BareNameOrigin::FormMember, all_env);
            }
        }

        // Resolve every known implicit member before treating an incomplete surface
        // as a gap. A known form property still owns the target when sibling facts
        // are missing from the platform snapshot.
        if usage == BareNameUse::AssignmentTarget && self.implicit_self_surface_has_bare_fields() {
            if crate::this_object_attr::standard_member_presence_unknown(self.db, &resolver, name) {
                return BareNameResolution::Indeterminate {
                    gaps: vec![BareNameGap::MissingImplicitReceiverSurface],
                };
            }
            // A write to a bare name rests on the receiver's properties.
            let miss = self.bare_name_miss(MemberSurface::Fields);
            if matches!(
                &miss,
                BareNameResolution::Indeterminate { gaps }
                    if gaps.contains(&BareNameGap::MissingImplicitReceiverSurface)
            ) {
                return miss;
            }
        }

        let workspace_owns_common_module = resolver.user_common_module_exists(self.db, name);

        // Implicit `ЭтотОбъект` members (attributes, tabular sections, record-set fields) of the
        // current object/record-set module win over a same-named common module: in that module
        // the bare name denotes the object's own member, not the workspace module. Resolution
        // returns `None` outside an object/record-set module, so a plain common-module name (no
        // colliding member) falls through to the common-module typing below.
        if !user_shadows && !body_binding_shadows {
            if let Some(ty) =
                crate::this_object_attr::resolve_this_object_member(self.db, &resolver, name)
            {
                trace!("resolved {} as implicit ЭтотОбъект.{} member", name, name);
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        if !user_shadows && !body_binding_shadows {
            if let Some(ty) =
                crate::this_object_attr::resolve_this_record_set_member(self.db, &resolver, name)
            {
                trace!("resolved {} as implicit record-set ЭтотОбъект.{} member", name, name);
                return found(ty, BareNameOrigin::ObjectMember, all_env);
            }
        }

        if self.assignment_target_names.contains(&NormName::intern(name.as_str()))
            && self.implicit_local_reaches(expr_id, name)
        {
            return found(self.db.unknown(), BareNameOrigin::FlowLocal, all_env);
        }

        // A bare common-module reference (`ОбщегоНазначения`, used directly) is a value of that
        // module's type, so member calls / hover / completion resolve against its API. Object
        // members above already won; the remaining shadow guard mirrors
        // `dispatch_bare_ident_field_call` (local assignment, declared binding, user
        // method/variable, form attribute / form-self resolved earlier). A module named like a
        // builtin global bailed to Unknown at the builtin check and is resolved by name dispatch.
        if workspace_owns_common_module
            && !user_shadows
            && !body_binding_shadows
            && !assigned_in_body
        {
            if let Some(canonical) = self.canonical_common_module_name(name) {
                trace!("resolved {} as common module type", name);
                return found(
                    self.db.common_module(canonical, ConfigId::Root),
                    BareNameOrigin::CommonModule,
                    all_env,
                );
            }
        }

        // A manager module may qualify one of its own methods with the metadata
        // object's name (`ТестовыйОтчёт.Метод()`). Name dispatch already treats
        // that spelling as this module's object manager; classify the root the
        // same way so it cannot simultaneously become `Absent`.
        if !assigned_in_body {
            if let Some((mdo_type, self_name)) =
                crate::this_object::resolve_this_manager_owner(self.db, &resolver)
            {
                if name.as_str().fold_lower() == self_name.as_str().fold_lower() {
                    return found(
                        self.db.object_manager(
                            mdo_type,
                            self_name.as_str().to_string(),
                            &RootConfigCtx,
                        ),
                        BareNameOrigin::SelfName,
                        all_env,
                    );
                }
            }
        }

        // Everything below denotes a PLATFORM global, so a user symbol holding the
        // name rules them all out. Declared bindings, module variables/methods,
        // form and `ЭтотОбъект` members have already returned above; what remains
        // is an implicit local written earlier in this body and a workspace common
        // module.
        let user_holds_name = workspace_owns_common_module || assigned_in_body;

        // Exported application-context variables are user globals and therefore
        // shadow platform globals, just as exported user methods shadow platform
        // global functions on the call path.
        if !user_holds_name {
            if let Some(export) = self.global_read_export(name) {
                self.check_member_env(
                    expr_id,
                    name,
                    export.availability,
                    EnvMemberKind::GlobalVariable,
                );
                return found(self.db.unknown(), BareNameOrigin::GlobalExport, export.availability);
            }
        }

        // Metadata collections are the exception, and it is not a stylistic one: a
        // collection name is a Global-context PROPERTY, and assigning to it does not
        // declare a local — the platform refuses the write ("property is not
        // writable") — so the name keeps denoting the collection throughout the body.
        // Only a declared owner takes it, and every declared owner has returned
        // above. `manager_collection_shadowed` judges the same way, so this typing
        // and the availability diagnostic stay in agreement.
        if !workspace_owns_common_module {
            if let Some(mdo_type) = bsl_metadata::MdoType::from_plural(name.as_str()) {
                if mdo_type.manager_type_prefix().is_some()
                    || mdo_type == bsl_metadata::MdoType::PaletteColor
                {
                    trace!("resolved {} as manager collection {:?}", name, mdo_type);
                    self.check_manager_collection_env(expr_id, name, mdo_type);
                    let availability =
                        crate::platform_global_lookup::manager_collection_env(mdo_type);
                    return found(
                        self.db.manager_collection(mdo_type),
                        BareNameOrigin::ManagerCollection,
                        availability,
                    );
                }
            }
        }

        if !user_holds_name {
            if let Some((id, env)) =
                crate::platform_global_lookup::resolve_platform_global_property(self.db, name)
            {
                trace!("resolved {} as platform global → {:?}", name, id);
                self.check_member_env(expr_id, name, env, EnvMemberKind::GlobalProperty);
                self.check_min_platform(expr_id, name, || {
                    crate::min_platform::global_property(name.as_str())
                });
                self.check_compat_mode(expr_id, name, || {
                    crate::compat_mode::hidden_global(name.as_str())
                });
                return found(id, BareNameOrigin::PlatformProperty, env);
            }
        }

        if !user_holds_name {
            if let Some(symbol) =
                bsl_platform::PlatformGlobalCatalog::instance().lookup(name.as_str())
            {
                if symbol.kind == bsl_platform::PlatformGlobalKind::Property
                    && symbol.capabilities.readable_as_value == Some(true)
                {
                    let availability = hir_def::execution_env::EnvFlags::from_platform_context(
                        symbol.context.as_ref(),
                    );
                    self.check_member_env(
                        expr_id,
                        name,
                        availability,
                        EnvMemberKind::GlobalProperty,
                    );
                    self.check_min_platform(expr_id, name, || {
                        crate::min_platform::global_property(name.as_str())
                    });
                    self.check_compat_mode(expr_id, name, || {
                        crate::compat_mode::hidden_global(name.as_str())
                    });
                    return found(
                        self.db.unknown(),
                        BareNameOrigin::PlatformProperty,
                        availability,
                    );
                }
            }
        }

        if !user_holds_name {
            if let Some(id) =
                crate::platform_global_lookup::resolve_platform_system_enum_type(self.db, name)
            {
                trace!("resolved {} as platform system enum → {:?}", name, id);
                let availability = bsl_platform::PlatformGlobalCatalog::instance()
                    .lookup(name.as_str())
                    .map_or(all_env, |symbol| {
                        hir_def::execution_env::EnvFlags::from_platform_context(
                            symbol.context.as_ref(),
                        )
                    });
                self.check_member_env(expr_id, name, availability, EnvMemberKind::Type);
                self.check_min_platform(expr_id, name, || {
                    crate::min_platform::platform_type(name.as_str())
                });
                return found(id, BareNameOrigin::PlatformSystemEnum, availability);
            }
        }

        if resolved.is_some() && !resolver_says_builtin {
            return found(self.db.unknown(), BareNameOrigin::UserBinding, all_env);
        }

        // A conditionally declared standard attribute whose presence this object's own
        // properties refute (`ЭтоГруппа` of a non-hierarchical catalog, `Код` of a
        // zero-length code) is a proven absence: the configuration metadata decides it,
        // so no platform member-surface attestation is needed. The same holds for a field
        // the effective object has and the extension does not borrow: its absence from the
        // lexical surface is stated by the configuration, not by a possibly incomplete
        // platform snapshot. Only a plain value read is owned here: a bare call keeps the
        // call channel's conservative silence, and the unknown-name miss below stays gated
        // on that attestation.
        if usage == BareNameUse::ReadValue
            && !self.reading_bare_call_callee
            && (crate::this_object_attr::standard_member_known_absent(self.db, &resolver, name)
                || crate::this_object_attr::this_object_member_known_unborrowed(
                    self.db, &resolver, name,
                ))
        {
            return BareNameResolution::Absent;
        }

        // The callee of a bare call is read as a value before the call channel runs, but
        // the verdict about it rests on the receiver's methods; `reading_bare_call_callee`
        // is set exactly while that callee path is inferred, and an assignment target is
        // never one.
        let surface = if usage == BareNameUse::ReadValue && self.reading_bare_call_callee {
            MemberSurface::Methods
        } else {
            MemberSurface::Fields
        };
        if surface == MemberSurface::Fields
            && crate::this_object_attr::standard_member_presence_unknown(self.db, &resolver, name)
        {
            return BareNameResolution::Indeterminate {
                gaps: vec![BareNameGap::MissingImplicitReceiverSurface],
            };
        }
        self.bare_name_miss(surface)
    }

    /// What a miss of every owner amounts to: `Absent` only when the user global
    /// surface, configuration root, platform catalog and the implicit receiver's
    /// `surface` (the one the miss rests on: methods for a call, properties for a
    /// read or write) are complete.
    fn bare_name_miss(&mut self, surface: MemberSurface) -> BareNameResolution {
        // Building the cached maps also records whether every user-global body
        // (global common + application modules) was readable and enumerable.
        self.global_export_map();
        let mut gaps = Vec::new();
        if self.global_surface_incomplete {
            gaps.push(BareNameGap::UnreadUserGlobalSurface);
        }
        if !self.db.workspace_load_complete()
            || !self.db.file_has_visible_config(self.context_file_id)
        {
            gaps.push(BareNameGap::MissingConfigurationRoot);
        }
        if self.implicit_self_surface_is_missing(surface) {
            gaps.push(BareNameGap::MissingImplicitReceiverSurface);
        }

        let target = self.db.target_platform_version();
        let platform_status =
            bsl_platform::PlatformGlobalCatalog::instance().status_for_target(target.as_deref());
        classify_bare_name_miss(gaps, platform_status)
    }

    /// Whether the implicit receiver's `surface` is a gap, so a bare name no owner
    /// claimed cannot be called absent.
    ///
    /// ONE surface is asked, the one the verdict rests on: a bare CALL rests on the
    /// receiver's methods, a bare READ (and a write to a bare name) on its fields. Asking
    /// for both would close the gate for every type that can only ever be attested for
    /// one of them - a form is extended by the configuration, so its properties are open
    /// and its attestation covers the methods alone (`OVERLAYS.md`) - however complete
    /// the attested surface is.
    fn implicit_self_surface_is_missing(&self, surface: MemberSurface) -> bool {
        let receiver_surface = self.implicit_self_surface();
        let data = bsl_platform::PlatformData::instance();
        match receiver_surface {
            ImplicitSelfSurface::PlatformTypes(type_names) => {
                // A borrowed managed form (`<BaseForm>`) needs both its merged base
                // dialog (for inherited main-attribute extensions) and a readable paired
                // base module (for base-module procedures) before a missing bare call or
                // name can be proved absent.
                let base_form_incomplete = self.get_resolver().module_id().is_some_and(|id| {
                    self.db.module_metadata(id).form.as_deref().is_some_and(|form| {
                        if !form.has_base_form() {
                            return false;
                        }
                        if !form.base_form_merged() {
                            return true;
                        }
                        match (self.weaving_base, self.effective_extension) {
                            (Some(base_module), _) => self.db.file_is_unread(base_module.file_id),
                            // Effective inference only runs once the base module was read and spliced.
                            (None, Some(_)) => false,
                            (None, None) => true,
                        }
                    })
                });
                if base_form_incomplete {
                    return true;
                }
                // A missing candidate may still own the name even if another type is known.
                // Present type records are not enough: the corpus must also attest that
                // their member lists are complete before a missing bare member is absent.
                !platform_types_surface_attested(data, &type_names, surface)
            }
            ImplicitSelfSurface::Receiver(receiver_ty) => {
                // Manager modules have no bare implicit context fields (`module_implicit.rs`,
                // `implicit_self_surface_has_bare_fields`), so a bare value read never depends
                // on the manager's property surface.
                if surface == MemberSurface::Fields
                    && matches!(self.db.lookup_type(receiver_ty), TypeKind::ThisManager { .. })
                {
                    return false;
                }
                let platform_missing =
                    match implicit_receiver_platform_type_name(self.db, receiver_ty) {
                        Some(type_name) => {
                            !platform_member_surface_is_complete(data, &type_name, surface)
                        }
                        None => true,
                    };
                if platform_missing {
                    return true;
                }
                if surface == MemberSurface::Fields {
                    let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                        self.db,
                        self.context_file_id,
                    );
                    if crate::field_enum::metadata_fields_open(self.db, &obj_resolver, receiver_ty)
                    {
                        return true;
                    }
                }
                false
            }
            ImplicitSelfSurface::OrdinaryForm { types, owner } => {
                let form_surface_missing = !platform_types_surface_attested(data, &types, surface);
                let owner_surface_missing = match object_platform_type_name(owner.0) {
                    Some(type_name) => {
                        !platform_member_surface_is_complete(data, type_name, surface)
                    }
                    None => true,
                };
                let owner_fields_open = surface == MemberSurface::Fields && {
                    let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                        self.db,
                        self.context_file_id,
                    );
                    let owner_ty = self.db.mk_this_object(
                        ConfigId::Root,
                        MdoRefFacet::new(owner.0, owner.1.as_str().to_string()),
                    );
                    crate::field_enum::metadata_fields_open(self.db, &obj_resolver, owner_ty)
                };
                let owner_module_unread =
                    self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1);
                form_surface_missing
                    || owner_surface_missing
                    || owner_fields_open
                    || owner_module_unread
            }
            ImplicitSelfSurface::OrdinaryFormRead { types, main } => {
                // The variant is built for value reads: its list and register mains are
                // fields-only surfaces. A bare call of this receiver is still judged
                // (its callee verdict is computed, then silenced by
                // `implicit_receiver_call_is_silent`), so the asked surface is passed
                // through rather than pinned to `Fields`: an unattested method surface
                // then reads as a gap, the safe direction, instead of being waved
                // through on a fields attestation that says nothing about methods.
                let form_surface_missing = !platform_types_surface_attested(data, &types, surface);
                let main_surface_missing = match main {
                    crate::form_self::OrdinaryFormReadMain::List { english_head } => {
                        !platform_member_surface_is_complete(data, english_head, surface)
                    }
                    crate::form_self::OrdinaryFormReadMain::Register { kind, name } => {
                        let platform_missing =
                            match kind.platform_prefix().or_else(|| kind.bare_platform_type()) {
                                Some(type_name) => {
                                    !platform_member_surface_is_complete(data, type_name, surface)
                                }
                                None => true,
                            };
                        let register_fields_open = surface == MemberSurface::Fields && {
                            let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                                self.db,
                                self.context_file_id,
                            );
                            let receiver = self.db.metadata_ref(
                                kind,
                                name.as_str().to_string(),
                                &RootConfigCtx,
                            );
                            crate::field_enum::metadata_fields_open(
                                self.db,
                                &obj_resolver,
                                receiver,
                            )
                        };
                        let record_set_module_gap = kind
                            != hir_def::ty::MetadataKind::InformationRegisterRecordManager
                            && crate::field_enum::register_parent_for_kind(kind).is_some_and(
                                |mdo_type| {
                                    self.get_resolver()
                                        .record_set_module_has_unread_or_exported_var(
                                            self.db, mdo_type, &name,
                                        )
                                },
                            );
                        platform_missing || register_fields_open || record_set_module_gap
                    }
                    crate::form_self::OrdinaryFormReadMain::OwnOnly { main_surface_complete } => {
                        !main_surface_complete
                    }
                };
                form_surface_missing || main_surface_missing
            }
            ImplicitSelfSurface::Unreadable => true,
            ImplicitSelfSurface::None => false,
        }
    }

    fn infer_literal(&self, lit: &Literal) -> TypeId {
        match lit {
            Literal::Number(_) => self.db.number(None, None),
            Literal::String(_) => self.db.string(None, false),
            Literal::Date(_) => self.db.date(DateComponent::DateTime),
            Literal::Bool(_) => self.db.boolean(),
            Literal::Undefined => self.db.undefined(),
            Literal::Null => self.db.null(),
        }
    }

    fn infer_binary_op(&mut self, lhs: ExprId, rhs: ExprId, op: BinaryOp) -> TypeId {
        let lhs_ty = self.infer_expr(lhs);
        let rhs_ty = self.infer_expr(rhs);

        if op == BinaryOp::Add && self.loop_depth > 0 {
            let lhs_is_string = matches!(self.db.lookup_type(lhs_ty), TypeKind::String(_));
            let rhs_is_string = matches!(self.db.lookup_type(rhs_ty), TypeKind::String(_));
            for (operand, operand_ty, other_is_string) in
                [(lhs, lhs_ty, rhs_is_string), (rhs, rhs_ty, lhs_is_string)]
            {
                if other_is_string && self.is_object_reference(operand_ty) {
                    self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                        expr: operand,
                        kind: ImplicitDatabaseReadKind::RefPresentation {
                            cause: RefPresentationCause::Concat,
                        },
                    });
                }
            }
        }

        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                let lhs_kind = self.db.lookup_type(lhs_ty);
                let rhs_kind = self.db.lookup_type(rhs_ty);
                if op == BinaryOp::Add
                    && (matches!(lhs_kind, TypeKind::String(_))
                        || matches!(rhs_kind, TypeKind::String(_)))
                {
                    self.db.string(None, false)
                } else if matches!(lhs_kind, TypeKind::Number(_))
                    && matches!(rhs_kind, TypeKind::Number(_))
                {
                    self.db.number(None, None)
                } else {
                    self.db.unknown()
                }
            }

            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => self.db.boolean(),

            BinaryOp::And | BinaryOp::Or => self.db.boolean(),
        }
    }

    fn infer_unary_op(&mut self, expr: ExprId, op: UnaryOp) -> TypeId {
        let expr_ty = self.infer_expr(expr);

        match op {
            UnaryOp::Neg | UnaryOp::Plus => {
                let kind = self.db.lookup_type(expr_ty);
                if matches!(kind, TypeKind::Number(_)) {
                    self.db.number(None, None)
                } else {
                    self.db.unknown()
                }
            }
            UnaryOp::Not => self.db.boolean(),
        }
    }

    /// The plural as the SOURCE spells it, for a receiver literally written
    /// `<Collection>.<Object>` — or `None` when the chain is not spelled that way.
    ///
    /// Two conditions, and both are needed. The root name must be a spelling of the
    /// very collection the receiver resolved to: a variable can HOLD a collection
    /// (`Catalogs = Документы`), and then the spelling names one kind while the type is
    /// another — taking the plural from the source and the object from the type would
    /// have the adapter check a signature of a different metadata object entirely.
    /// And the name must not be held by a declared owner, which is the same verdict
    /// every other surface asks (`manager_collection_shadowed`): a local named
    /// `Документы` owns its name, so nothing about it is a global collection.
    ///
    /// The two-step form (`М = Справочники.Товары; М.Метод()`) fails the first
    /// condition and gets no verdict — nothing in that call is spelled redundantly,
    /// and there is no plural in it to name.
    fn spelled_out_collection_root(
        &mut self,
        receiver: ExprId,
        resolved_mdo: bsl_metadata::MdoType,
    ) -> Option<Name> {
        let Expr::Field { base: root, .. } = self.body.expr(receiver) else { return None };
        let root_id = ExprId::from_idx(*root);
        let Expr::Path(plural) = self.body.expr(root_id) else { return None };
        let plural = plural.clone();
        if bsl_metadata::MdoType::from_plural(plural.as_str()) != Some(resolved_mdo) {
            return None;
        }
        (!self.manager_collection_shadowed(&plural)).then_some(plural)
    }

    /// A common module named like the manager whose module this is still denotes
    /// the common module (it extends the global context), so a call through it is
    /// not the self-qualified access that verdict names.
    fn in_manager_module(&self) -> bool {
        crate::this_object::resolve_this_manager_owner(self.db, &self.get_resolver()).is_some()
    }

    fn report_self_qualified_manager_diagnostic(
        &mut self,
        call_expr: ExprId,
        receiver: ExprId,
        receiver_ty: TypeId,
    ) {
        let Expr::Path(receiver_name) = self.body.expr(receiver) else { return };
        let receiver_key = NormName::intern(receiver_name.as_str());
        if self.var_types.contains_key(&receiver_key) || self.body_declares_binding(receiver_name) {
            return;
        }
        let TypeKind::ObjectManager(facet) = self.db.lookup_type(receiver_ty) else { return };
        let resolver = self.get_resolver();
        if resolver.resolve_module_variable(self.db, receiver_name).is_some() {
            return;
        }
        let Some((owner_kind, owner_name)) =
            crate::this_object::resolve_this_manager_owner(self.db, &resolver)
        else {
            return;
        };
        if facet.mdo == owner_kind
            && facet.name.as_str().fold_lower() == owner_name.as_str().fold_lower()
            && receiver_name.as_str().fold_lower() == owner_name.as_str().fold_lower()
        {
            self.push_inference_diagnostic(InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                expr: call_expr,
                module: receiver_name.clone(),
            });
        }
    }

    /// The two verdicts a spelled-out manager chain carries: the object may be the
    /// enclosing module's own (`Справочники.Товары.Метод()` inside the manager module
    /// of `Товары` is a detour), and the call may omit required parameters.
    ///
    /// Lowering decided both from three strings, and both need the ownership verdict,
    /// which lowering does not have — that is why they live here now. Whether either
    /// APPLIES is still the adapter's call: it reads the module's metadata and the
    /// callee's signature and returns nothing when they do not fit. Emitting before
    /// the method is resolved keeps that division exactly where it was.
    fn report_spelled_out_chain_diagnostics(
        &mut self,
        call_expr: ExprId,
        receiver: ExprId,
        resolved_mdo: bsl_metadata::MdoType,
        mdo_name: &Name,
        method_name: &Name,
        args: &[ExprId],
    ) {
        let Some(plural) = self.spelled_out_collection_root(receiver, resolved_mdo) else { return };
        self.push_inference_diagnostic(InferenceDiagnostic::RedundantAccessToObjectThreeLevel {
            expr: call_expr,
            mdo_type: plural.clone(),
            mdo_name: mdo_name.clone(),
        });
        let arg_presence: Vec<bool> =
            args.iter().map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing)).collect();
        self.push_inference_diagnostic(InferenceDiagnostic::MissedRequiredParameterManagerModule {
            expr: call_expr,
            callee: method_name.clone(),
            mdo_type: plural,
            mdo_name: mdo_name.clone(),
            args: arg_presence,
        });
    }

    fn note_query_call_site(&mut self, call: ExprId) {
        if !self.in_dead_branch {
            self.query_call_sites.push((call, self.loop_depth > 0));
        }
    }

    fn infer_call(&mut self, call_expr: ExprId, callee: ExprId, args: &[ExprId]) -> TypeId {
        let callee_expr = self.body.expr(callee);
        if let Expr::Field { base, field } = callee_expr {
            let base_id = ExprId::from_idx(*base);
            let method_name = field.clone();

            let mut receiver_ty = self.infer_expr(base_id);
            if let Some(checked) = self.type_checked_receiver(base_id) {
                self.checked_receivers.insert(base_id, checked);
                // A check proves only what it names, so it overrides inference only where it
                // says something new. The part of the inferred type already assignable to the
                // proven one is confirmed and kept: replacing it with the bare checked type
                // would drop detail the check never spoke of (a query result's columns).
                receiver_ty = self.confirmed_by_type_check(receiver_ty, checked).unwrap_or(checked);
                self.expr_types.insert(base_id, receiver_ty);
            }

            if let Some(value) =
                crate::method_resolution::data_object_or_empty(self.db, receiver_ty)
            {
                receiver_ty = value;
            }

            if !self.is_unknown(receiver_ty) {
                self.report_self_qualified_manager_diagnostic(callee, base_id, receiver_ty);
            }

            if self.is_unknown(receiver_ty) {
                let base_expr = self.body.expr(base_id).clone();
                if let Expr::Path(path_name) = base_expr {
                    match self.dispatch_bare_ident_field_call(
                        &path_name,
                        &method_name,
                        args,
                        base_id,
                        callee,
                    ) {
                        BareReceiverDispatch::Resolved(return_ty) => {
                            self.expr_types.insert(callee, self.db.unknown());
                            return return_ty;
                        }
                        BareReceiverDispatch::Receiver(ty) => receiver_ty = ty,
                        BareReceiverDispatch::Unhandled => {}
                    }
                }
            }

            for arg in args {
                self.infer_expr(*arg);
            }

            let workspace_receiver_ty =
                crate::this_object::coerce_to_metadata_ref_id(self.db, receiver_ty)
                    .unwrap_or(receiver_ty);
            let workspace_receiver_kind = self.db.lookup_type(workspace_receiver_ty);
            if let TypeKind::CommonModule(facet) = &workspace_receiver_kind {
                let module = hir_def::Name::new(&facet.name);
                if let Some(category) = guarded_module_call(&facet.name, method_name.as_str()) {
                    self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                        expr: callee,
                        category,
                    });
                }
                // A bare module name as receiver (not a variable that holds a module) keeps the
                // self-qualified-access and missed-parameter diagnostics that the name dispatch
                // emits — the handlers filter further (TwoLevel only fires when the called module
                // is the current one). A local receiver is excluded by the same ownership verdict
                // used for its read, including the registration's compile environment.
                let mut static_receiver = false;
                if let Expr::Path(recv) = self.body.expr(base_id) {
                    let recv = recv.clone();
                    if !self
                        .body_owns_bare_name_at(&recv, base_id, BareNameUse::ReadValue)
                        .assigned_in_body
                    {
                        static_receiver = true;
                        let arg_presence: Vec<bool> = args
                            .iter()
                            .map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing))
                            .collect();
                        if !self.in_manager_module() {
                            self.push_inference_diagnostic(
                                InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                                    expr: callee,
                                    module: module.clone(),
                                },
                            );
                        }
                        self.push_inference_diagnostic(
                            InferenceDiagnostic::MissedRequiredParameterCommonModule {
                                expr: callee,
                                callee: method_name.clone(),
                                module: module.clone(),
                                args: arg_presence,
                            },
                        );
                    }
                }
                let suppress_unresolved =
                    !static_receiver && self.receiver_may_hold_open_result(base_id);
                let return_ty = self.infer_qualified_call(
                    &module,
                    &method_name,
                    args,
                    callee,
                    static_receiver,
                    suppress_unresolved,
                );
                self.expr_types.insert(callee, self.db.unknown());
                return return_ty;
            }
            // The spelled-out-chain report belongs to the manager receiver, not to
            // whether a user method answers, so it fires before resolution — the
            // same position it held when this was three separate branches.
            if let TypeKind::ObjectManager(facet) = &workspace_receiver_kind {
                self.report_spelled_out_chain_diagnostics(
                    call_expr,
                    base_id,
                    facet.mdo,
                    &hir_def::Name::new(&facet.name),
                    &method_name,
                    args,
                );
            }

            let resolver = self.get_resolver();
            match crate::method_resolution::resolve_user_call(
                self.db,
                receiver_ty,
                &method_name,
                &resolver,
            ) {
                crate::method_resolution::UserCallTarget::Method(hit) => {
                    let crate::method_resolution::UserCall { route, resolution, mdo_name } = hit;
                    if !resolution.is_export && !self.receiver_may_hold_open_result(base_id) {
                        // The object route names the COERCED receiver, the other two
                        // the one as written; the spellings differ only on
                        // `ЭтотОбъект`/`ЭтотМенеджер`.
                        let named_ty = match route {
                            crate::method_resolution::UserCallRoute::ObjectModule => {
                                workspace_receiver_ty
                            }
                            _ => receiver_ty,
                        };
                        let receiver_name = receiver_display_name(self.db, named_ty)
                            .unwrap_or_else(|| mdo_name.clone());
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                            expr: callee,
                            receiver_name,
                            method_name: method_name.clone(),
                            kind: UnresolvedMethodKind::MethodNotExport,
                        });
                    }
                    if matches!(
                        workspace_receiver_kind,
                        TypeKind::MetadataRef(ref facet)
                            if matches!(facet.kind, hir_def::ty::MetadataKind::ExternalDataProcessorObject | hir_def::ty::MetadataKind::ExternalReportObject)
                    ) {
                        self.check_external_object_callee_env(
                            callee,
                            &method_name,
                            resolution.method_id,
                        );
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    self.user_call_targets.insert(callee, vec![resolution.method_id]);
                    let return_ty =
                        self.effective_local_return(resolution.method_id).unwrap_or_else(|| {
                            self.documented_return(resolution.method_id, resolution.return_type)
                        });
                    let Ok(candidates) = crate::user_call_candidates::for_resolved_method(
                        self.db,
                        resolution.method_id,
                        return_ty,
                    ) else {
                        return self.db.unknown();
                    };
                    return self.record_candidate_call_arg_binding(callee, args, candidates);
                }
                crate::method_resolution::UserCallTarget::BodyUnread => {
                    // Fall through exactly like a missing user method: the platform
                    // surface is still worth resolving. Only the verdict is barred.
                    self.calls_with_unread_target.insert(callee);
                }
                crate::method_resolution::UserCallTarget::NotUserMethod => {}
            }

            let refine_ctx = crate::method_lookup::RefineCtx {
                db: self.db,
                file_id: self.context_file_id,
                owner: self.owner,
                body: &self.body,
                dispatch_expr_id: callee,
                receiver_expr_id: base_id,
                call_args: args,
            };
            let result = match (!self.is_platform_member_removed(receiver_ty, &method_name, false))
                .then(|| {
                    crate::method_lookup::lookup_method_with_refinement(
                        self.db,
                        receiver_ty,
                        &method_name,
                        Some(&refine_ctx),
                    )
                })
                .flatten()
            {
                Some(info) => {
                    self.push_deprecated_platform_member_diagnostic(
                        callee,
                        receiver_ty,
                        &method_name,
                        false,
                    );
                    self.check_member_env(callee, &method_name, info.env, EnvMemberKind::Method);
                    self.check_min_platform_type_member(callee, receiver_ty, &method_name, false);
                    let mut candidates = info.candidates;
                    let arg_idxs: Vec<ExprIdx> = args.iter().map(|arg| arg.to_idx()).collect();
                    self.select_returns_by_type_argument(&mut candidates, &arg_idxs);
                    if self.form_self_receiver_name(base_id).is_some() {
                        if let Some(value_ty) =
                            self.form_attribute_to_value_return(&method_name, args)
                        {
                            for signature in candidates.signatures_mut() {
                                signature.return_ty = value_ty;
                            }
                        }
                    }
                    if let Some(value_ty) =
                        self.map_key_answer(call_expr, base_id, receiver_ty, &method_name, args)
                    {
                        for signature in candidates.signatures_mut() {
                            signature.return_ty = value_ty;
                        }
                    }
                    // Same coercion the user cascade dispatched on: the manager
                    // receiver and the workspace receiver are one value.
                    if let TypeKind::ObjectManager(facet) = &workspace_receiver_kind {
                        if facet.mdo == bsl_metadata::MdoType::Constant {
                            let mdo_name = hir_def::Name::new(&facet.name);
                            self.refine_constant_candidates(
                                &mdo_name,
                                &method_name,
                                &mut candidates,
                            );
                        }
                    }
                    let ret = self.record_candidate_call_arg_binding(callee, args, candidates);
                    if self.loop_depth > 0
                        && !self.calls_with_unread_target.contains(&callee)
                        && matches!(self.db.lookup_type(receiver_ty), TypeKind::ObjectManager(_))
                        && [
                            ("НайтиПоКоду", "FindByCode"),
                            ("НайтиПоНаименованию", "FindByDescription"),
                            ("НайтиПоНомеру", "FindByNumber"),
                            ("НайтиПоРеквизиту", "FindByAttribute"),
                        ]
                        .iter()
                        .any(|(ru, en)| {
                            crate::method_lookup::is_platform_name_str(method_name.as_str(), ru, en)
                        })
                        && self.platform_read_call_is_resolved(callee, false)
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                            expr: call_expr,
                            kind: ImplicitDatabaseReadKind::ManagerFind {
                                method: method_name.clone(),
                            },
                        });
                    }
                    ret
                }
                None => {
                    // `ЭтотОбъект.Метод()` in a managed form module. The form type
                    // carries no such platform member, so the module's own methods
                    // and the main attribute's form extension are the receiver's
                    // remaining surface — resolve and judge the methods exactly as
                    // the equivalent bare call, and report a miss of both: unlike a
                    // bare name, a self receiver has nowhere else to look.
                    if let Some(self_name) = self.form_self_receiver_name(base_id) {
                        let result = self
                            .infer_form_self_call(&self_name, &method_name, args, callee)
                            .unwrap_or_else(|| {
                                // `Прочитать`/`Записать` of an object form,
                                // `УстановитьТекущийВариант` of a report form.
                                if !self.implicit_receiver_owns_method(&method_name) {
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::UnresolvedMethodCall {
                                            expr: callee,
                                            receiver_name: self_name,
                                            method_name: method_name.clone(),
                                            kind: UnresolvedMethodKind::MethodNotFound,
                                        },
                                    );
                                }
                                self.db.unknown()
                            });
                        self.expr_types.insert(callee, self.db.unknown());
                        return result;
                    }
                    if !self.checked_receivers.contains_key(&base_id)
                        && (self.method_resolves_on_alternate_assignment(
                            base_id,
                            receiver_ty,
                            &method_name,
                        ) || self.branch_guard_rules_out_every_reaching_def(base_id)
                            || self.receiver_may_hold_open_result(base_id))
                    {
                        // Inference is sequential, so at this use the variable
                        // carries the type of its textually-last assignment even
                        // when that assignment lives in a sibling branch that
                        // cannot reach this use. If any other recorded assignment
                        // type resolves the method, the receiver type is a
                        // cross-branch artefact — stay silent instead of
                        // reporting a false unresolved call.
                        //
                        // The branch guard covers the other half: the definitions
                        // that do reach this use may all be ruled out by the
                        // condition the branch settled, and then nothing about the
                        // receiver is established here either.
                        //
                        // Neither applies to a receiver whose type a type check
                        // proved: that type is authoritative, whatever the reaching
                        // definitions establish or fail to establish on their own.
                    } else if let Some(receiver_name) = receiver_display_name(self.db, receiver_ty)
                        .or_else(|| self.record_sets_miss_receiver_name(receiver_ty, &method_name))
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                            expr: callee,
                            receiver_name,
                            method_name: method_name.clone(),
                            kind: UnresolvedMethodKind::MethodNotFound,
                        });
                    } else if let Some(platform_type) =
                        self.closed_platform_type_candidate(receiver_ty)
                    {
                        // A platform type whose member surface is attested as
                        // complete is a closed receiver: the extract lists every
                        // method it has, so a miss is the platform's own answer
                        // and not a gap in the corpus — provided the receiver
                        // holds such a type on every path reaching the call, not
                        // only on the one the walk saw last. The name is the
                        // receiver to the reader — the platform type in the
                        // spelling the corpus uses.
                        if self.is_closed_platform_object(receiver_ty, MemberSurface::Methods) {
                            if self.platform_method_miss_holds_on_every_path(base_id, &method_name)
                            {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::UnresolvedMethodCall {
                                        expr: callee,
                                        receiver_name: hir_def::Name::new(&platform_type),
                                        method_name: method_name.clone(),
                                        kind: UnresolvedMethodKind::MethodNotFound,
                                    },
                                );
                            }
                        } else {
                            let base_expr = self.body.expr(base_id).clone();
                            if let Expr::Path(receiver_path_name) = base_expr {
                                if matches!(
                                crate::platform_global_lookup::try_resolve_platform_global_member(
                                    self.db,
                                    &receiver_path_name,
                                    &method_name,
                                ),
                                crate::platform_global_lookup::PlatformGlobalLookup::KnownContainerMissingMember
                            ) {
                                    self.push_inference_diagnostic(
                                        InferenceDiagnostic::UnresolvedMethodCall {
                                            expr: callee,
                                            receiver_name: receiver_path_name,
                                            method_name: method_name.clone(),
                                            kind: UnresolvedMethodKind::MethodNotFound,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    self.db.unknown()
                }
            };
            self.expr_types.insert(callee, self.db.unknown());
            return result;
        }

        let bare_callee_name: Option<hir_def::Name> = match callee_expr {
            Expr::Path(n) => Some(n.clone()),
            _ => None,
        };

        // A global common module's exported method is callable unqualified — it extends
        // the global context, so it shadows a same-named platform global function. A
        // same-module method (checked here) still wins, keeping Local → Module → Global-CM
        // → Platform precedence.
        // Judged before the early return below: that return withholds a verdict when
        // some global module body could not be read, because an unknown export may
        // own the name and the platform contract would be the wrong yardstick. This
        // verdict is about who owns the name, not about the argument contract, and a
        // stranger's unreadable body must not silence it.
        if let Some(name) = &bare_callee_name {
            let name = name.clone();
            if let Some(category) = guarded_global_call(name.as_str()) {
                if !self.is_call_name_shadowed(&name) {
                    self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                        expr: callee,
                        category,
                    });
                }
            }
        }

        // Variables never own a call name: a parameter, a `Перем` (in the body or the
        // module) or an implicit local named like a method leaves `Имя(...)` calling the
        // method — the module's own, a global export or the platform's. Checked on
        // 8.3.17 and 8.3.27; BSL has no way to call a variable's value.
        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) {
                if let Some(ret) = self.resolve_bare_global_export(name, args, callee) {
                    return ret;
                }
                // The name is not in the known global surface — but if a visible global
                // common module has a body nobody could read, that surface is not the
                // whole one. The unknown body may export this very name, and a global
                // export shadows the platform global, so falling through to the platform
                // signature would measure the call against a contract that never applied.
                if self.global_surface_partly_unknown {
                    for arg in args {
                        self.infer_expr(*arg);
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    return self.db.unknown();
                }
            }
        }

        if let Some(name) = &bare_callee_name {
            if let Some(ret) = self.resolve_bare_receiver_call_over_global(name, args, callee) {
                return ret;
            }
        }

        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) || is_proceed_with_call_name(name) {
                let name = name.clone();
                let target = self.db.target_platform_version();
                let removed_global = !is_proceed_with_call_name(&name)
                    && bsl_platform::PlatformDataInner::instance()
                        .get_global_function(name.as_str())
                        .is_some_and(|f| f.is_removed_in(target.as_deref()));
                if let Some(sigs) = (!removed_global)
                    .then(|| builtin::builtin_functions().get(name.as_str()))
                    .flatten()
                {
                    debug_assert!(
                        !sigs.is_empty(),
                        "BuiltinFunctions::get must never return an empty overload set"
                    );

                    if let Some(first) = sigs.first() {
                        self.check_member_env(
                            callee,
                            &name,
                            first.env(),
                            EnvMemberKind::GlobalFunction,
                        );
                    }
                    // Platform version / compatibility checks apply only when no shadowed
                    // global export or user declaration owns this bare name.
                    if (self.min_platform.is_some() || self.compat_mode.is_some())
                        && !self.is_call_name_shadowed(&name)
                    {
                        self.check_min_platform(callee, &name, || {
                            crate::min_platform::global_function(name.as_str())
                        });
                        self.check_compat_mode(callee, &name, || {
                            crate::compat_mode::hidden_global(name.as_str())
                        });
                    }

                    for arg in args {
                        self.infer_expr(*arg);
                    }
                    if let Some(function) =
                        crate::metadata_path::MetadataPathFunction::of(name.as_str())
                    {
                        self.check_metadata_path_argument(function, &name, args);
                    }
                    let Some(callable) = builtin::builtin_functions().callable_id(name.as_str())
                    else {
                        return self.db.unknown();
                    };
                    let Ok(mut candidates) = crate::call_resolution::CallCandidateSet::try_from(
                        sigs.iter()
                            .enumerate()
                            .map(|(ordinal, signature)| {
                                signature.to_call_signature(self.db, callable, ordinal)
                            })
                            .collect::<Vec<_>>(),
                    ) else {
                        return self.db.unknown();
                    };
                    // Weaving `&Вместо`: a bare `ПродолжитьВызов(...)` invokes the original base
                    // method, so (a) its result is that method's return type, not the platform
                    // global's generic return, and (b) it must pass a valid argument count for that
                    // method — the platform global is variadic, so the arity check above never fires
                    // and the base-method arity is enforced here instead. Both apply only inside a
                    // `&Вместо` interceptor (`proceed_*` are `None` everywhere else → no change).
                    if is_proceed_with_call_name(&name) {
                        if let Some(proceed_ty) = self.proceed_return {
                            for candidate in candidates.signatures_mut() {
                                candidate.return_ty = proceed_ty;
                            }
                        }
                    }
                    let ret = self.record_candidate_call_arg_binding(callee, args, candidates);
                    if self.loop_depth > 0
                        && crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "Строка",
                            "String",
                        )
                        && args.len() == 1
                        && !self.is_call_name_shadowed(&name)
                        && self.platform_read_call_is_resolved(callee, true)
                        && self
                            .expr_types
                            .get(&args[0])
                            .is_some_and(|ty| self.is_object_reference(*ty))
                    {
                        self.push_inference_diagnostic(InferenceDiagnostic::ImplicitDatabaseRead {
                            expr: call_expr,
                            kind: ImplicitDatabaseReadKind::RefPresentation {
                                cause: RefPresentationCause::Cast,
                            },
                        });
                    }
                    if self.loop_depth > 0 {
                        // `СтрШаблон` takes the template first; every later argument is printed.
                        let first_printed = if crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "СтрШаблон",
                            "StrTemplate",
                        ) {
                            Some(1)
                        } else if crate::method_lookup::is_platform_name_str(
                            name.as_str(),
                            "Сообщить",
                            "Message",
                        ) {
                            Some(0)
                        } else {
                            None
                        };
                        if let Some(first) = first_printed {
                            if !self.is_call_name_shadowed(&name)
                                && self.platform_read_call_is_resolved(callee, true)
                            {
                                for &arg in args.iter().skip(first) {
                                    if self
                                        .expr_types
                                        .get(&arg)
                                        .is_some_and(|ty| self.is_object_reference(*ty))
                                    {
                                        self.push_inference_diagnostic(
                                            InferenceDiagnostic::ImplicitDatabaseRead {
                                                expr: arg,
                                                kind: ImplicitDatabaseReadKind::RefPresentation {
                                                    cause: RefPresentationCause::Call {
                                                        name: name.clone(),
                                                    },
                                                },
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let ret = self.refine_first_argument_return(&name, args, ret);
                    if is_proceed_with_call_name(&name) {
                        if let Some((required, total)) = self.proceed_arity {
                            if args.len() < required || args.len() > total {
                                self.push_inference_diagnostic(
                                    InferenceDiagnostic::MismatchedArgCount {
                                        call_expr: callee,
                                        required_count: required,
                                        total_count: total,
                                        found: args.len(),
                                        version_limit: None,
                                    },
                                );
                            }
                        }
                    }
                    self.expr_types.insert(callee, self.db.unknown());
                    return ret;
                }
            }
        }

        // The exact EDT catalog contains a handful of current global functions
        // absent from the older HBK signature corpus. They are still known
        // callables; infer arguments and availability, but keep the return type
        // unknown until a signature is available.
        if let Some(name) = &bare_callee_name {
            if !self.bare_module_method_exists(name) {
                let target = self.db.target_platform_version();
                if let Some(symbol) = bsl_platform::PlatformGlobalCatalog::instance()
                    .lookup_for_target(target.as_deref(), name.as_str())
                {
                    if symbol.kind == bsl_platform::PlatformGlobalKind::Function
                        && symbol.capabilities.callable == Some(true)
                    {
                        let availability = hir_def::execution_env::EnvFlags::from_platform_context(
                            symbol.context.as_ref(),
                        );
                        self.check_member_env(
                            callee,
                            name,
                            availability,
                            EnvMemberKind::GlobalFunction,
                        );
                        self.check_min_platform(callee, name, || {
                            crate::min_platform::global_function(name.as_str())
                        });
                        if self.compat_mode.is_some() && !self.is_call_name_shadowed(name) {
                            self.check_compat_mode(callee, name, || {
                                crate::compat_mode::hidden_global(name.as_str())
                            });
                        }
                        for arg in args {
                            self.infer_expr(*arg);
                        }
                        self.expr_types.insert(callee, self.db.unknown());
                        return self.db.unknown();
                    }
                }
            }
        }

        let callee_ty = self.infer_bare_call_callee(callee);

        for arg in args {
            self.infer_expr(*arg);
        }

        let callee_kind = self.db.lookup_type(callee_ty);
        if let TypeKind::Function(facet) = callee_kind {
            let candidates = crate::call_resolution::CallCandidateSet::from_function_facet(facet);
            self.record_candidate_call_arg_binding(callee, args, candidates);
            return facet.returns;
        }
        // The callee expression typed above reads the name as a VALUE, so a variable of the
        // name — parameter, `Перем`, implicit local (`Соединение = Соединение(...)` in BSP) —
        // answered it. The call itself looks among methods only.
        if let Some(name) = bare_callee_name.as_ref() {
            if let Some(return_ty) = self.infer_local_method_call(name, args, callee) {
                return return_ty;
            }
            // The verdict recorded for the callee is about a value read. When a variable
            // answered that read it says nothing about the call, which needs the verdict
            // the cascade gives with no variable: a name no method owns does not compile
            // even with a parameter of that name in scope.
            let verdict = if self.variable_holds_name(name) {
                // The callee flag is already restored here, so the call is named explicitly.
                match self.bare_name_miss(MemberSurface::Methods) {
                    BareNameResolution::Absent => BareNameVerdict::Absent,
                    _ => BareNameVerdict::Indeterminate,
                }
            } else {
                self.bare_name_verdicts
                    .get(&callee)
                    .copied()
                    .unwrap_or(BareNameVerdict::Indeterminate)
            };
            self.report_absent_bare_call(name, callee, verdict);
            if let Some(value_ty) = self.form_attribute_to_value_return(name, args) {
                return value_ty;
            }
        }
        self.db.unknown()
    }

    /// A literal metadata path given to the platform function `name`
    /// ([`crate::metadata_path`]). Judged only in a module of the main configuration or
    /// of its extension, and only where the call really reaches the platform function:
    /// an external processor, a loose module or a project without the main
    /// configuration names objects of a configuration the analyzer cannot read, and a
    /// method of the module or a global export of the same name takes the call over.
    fn check_metadata_path_argument(
        &mut self,
        function: crate::metadata_path::MetadataPathFunction,
        name: &hir_def::Name,
        args: &[ExprId],
    ) {
        let Some(&path_expr) = args.first() else {
            return;
        };
        if self.bare_module_method_exists(name) || self.is_call_name_shadowed(name) {
            return;
        }
        self.check_metadata_path_literal(function, path_expr);
    }

    /// String arguments of `Новый ОписаниеТипов(...)`: type names, judged like the
    /// argument of `Тип` ([`crate::metadata_path`]). Of the two constructor forms —
    /// `(<Типы>, <Квалификаторы>…)` and `(<Исходное описание>, <Добавляемые типы>,
    /// <Вычитаемые типы>, <Квалификаторы>…)` — a string in one of the first three
    /// positions is a list of type names in either: qualifiers are never strings.
    fn check_type_description_arguments(&mut self, args: &[ExprId]) {
        for &arg in args.iter().take(3) {
            self.check_metadata_path_literal(
                crate::metadata_path::MetadataPathFunction::TypeDescription,
                arg,
            );
        }
    }

    /// `Новый ОписаниеТипов("Строка", , , , <Квалификаторы>)`: with the added and the removed
    /// types both omitted, the platform takes a list of types in the place of the source
    /// description, although the help documents the list for the other form only. With either
    /// of the two present it answers «Type mismatch» (run on 8.3.24 and 8.3.27).
    fn accept_type_list_as_source_description(
        &self,
        candidates: &mut crate::call_resolution::CallCandidateSet,
        args: &[ExprIdx],
    ) {
        let omitted = |position: usize| {
            args.get(position)
                .is_some_and(|arg| matches!(self.body.expr(ExprId::from_idx(*arg)), Expr::Missing))
        };
        if !omitted(1) || !omitted(2) {
            return;
        }
        let lower =
            |raw: &str| crate::lower::type_string::lower_param_type_string_typeid(self.db, raw);
        let source_description = lower("ОписаниеТипов");
        let accepted = self.db.union(vec![source_description, lower("Массив, Строка")]);
        for candidate in candidates.signatures_mut() {
            if let Some(first) = candidate.params.first_mut() {
                if first.ty == source_description {
                    first.ty = accepted;
                }
            }
        }
    }

    /// The literal `path_expr` judged as the metadata path `function` takes; silent on
    /// any other expression.
    fn check_metadata_path_literal(
        &mut self,
        function: crate::metadata_path::MetadataPathFunction,
        path_expr: ExprId,
    ) {
        let Expr::Literal(Literal::String(text)) = self.body.expr(path_expr) else {
            return;
        };
        let text = text.clone();
        // While the host loads the workspace every configuration reads as empty.
        if !self.db.workspace_load_complete()
            || self.in_uncompiled_branch
            || self.module_compiles_nowhere()
            || !self.db.file_has_visible_config(self.context_file_id)
        {
            return;
        }
        let resolver = crate::object_resolver::DbObjectResolver::new(self.db, self.context_file_id);
        let missing = crate::metadata_path::missing_metadata(function, &text, &resolver);
        if missing.is_empty() {
            return;
        }
        // Asked of a miss only: the answer looks for `Configuration.xml` on disk.
        if !self.db.file_in_main_configuration(self.context_file_id) {
            return;
        }
        // The module sees the base configuration and its own extension only, while at run
        // time every extension of the infobase is applied: an object or a value another
        // extension of the workspace adds is there when the call runs.
        let inventory = self.db.configurations_inventory();
        let workspace = crate::object_resolver::ConfigsObjectResolver(&inventory);
        let missing_in_workspace =
            crate::metadata_path::missing_metadata(function, &text, &workspace);
        for missing in missing {
            if missing_in_workspace.contains(&missing) {
                self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMetadataPath {
                    expr: path_expr,
                    missing,
                });
            }
        }
    }

    /// A bare call whose name is both a method of this module's implicit receiver
    /// and a platform global function. The platform binds it to the receiver:
    /// `ПолучитьФорму()` in an object module and `ПолучитьДанныеВыбора(Параметры)`
    /// in a manager module compile although the same-named globals require one and
    /// two arguments, and four arguments to `ПолучитьФорму` in an object module fail
    /// at the fourth ("Слишком много фактических параметров"), where the global
    /// accepts six (8.3.17 and 8.3.27). So the call is judged by the receiver's
    /// signature, exactly as the qualified `ЭтотОбъект.<Имя>(...)`.
    ///
    /// One documented exception: `ПолучитьДанныеВыбора` with two arguments in a
    /// manager module calls the global function (the manager method's help says
    /// so, and the probe returned the data of the type passed first).
    ///
    /// Only the `Receiver` surface. A value manager has no method that shares a name
    /// with a global function; a form's (`ПодключитьОбработчикОжидания`,
    /// `ОтключитьОбработчикОжидания`) take the global's parameters, so the global
    /// signature judges them alike. `None` leaves the call to the cascade.
    fn resolve_bare_receiver_call_over_global(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        let info = self.bare_receiver_global_method(name, args.len())?;
        for arg in args {
            self.infer_expr(*arg);
        }
        // No availability verdict here: the platform compiles a thick-client-only
        // receiver method (`ПолучитьФорму` of an ordinary-application object) in the
        // server context of the same module without complaint, so the method's
        // availability says nothing about whether this module compiles.
        let return_ty = self.record_candidate_call_arg_binding(callee, args, info.candidates);
        self.expr_types.insert(callee, self.db.unknown());
        Some(return_ty)
    }

    fn bare_receiver_global_method(
        &self,
        name: &Name,
        argument_count: usize,
    ) -> Option<crate::method_lookup::MethodInfo> {
        if name.is_missing() || self.bare_module_method_exists(name) {
            return None;
        }
        if !platform_global_is_callable(name) {
            return None;
        }
        if argument_count == 2
            && crate::method_lookup::is_platform_name_str(
                name.as_str(),
                "ПолучитьДанныеВыбора",
                "GetChoiceData",
            )
        {
            return None;
        }
        let ImplicitSelfSurface::Receiver(receiver_ty) = self.implicit_self_surface() else {
            return None;
        };
        crate::method_lookup::lookup_method_with_refinement(self.db, receiver_ty, name, None)
    }

    /// Whether the module's implicit receiver surface prevents proving that a bare call
    /// targets a platform global function (because the receiver surface is unreadable or
    /// its owner object module body was unread).
    pub(crate) fn implicit_self_surface_blocks_global_call_proof(&self) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::None
            | ImplicitSelfSurface::Receiver(_)
            | ImplicitSelfSurface::PlatformTypes(_) => false,
            ImplicitSelfSurface::OrdinaryForm { owner, .. } => {
                self.get_resolver().object_module_has_unread_body(self.db, owner.0, &owner.1)
            }
            ImplicitSelfSurface::Unreadable | ImplicitSelfSurface::OrdinaryFormRead { .. } => true,
        }
    }

    /// Whether the implicit receiver owns a method named `name` that shadows a bare
    /// platform global call.
    pub(crate) fn bare_receiver_shadows_global_call(
        &self,
        name: &Name,
        argument_count: usize,
    ) -> bool {
        if self.bare_receiver_global_method(name, argument_count).is_some() {
            return true;
        }
        matches!(self.implicit_self_surface(), ImplicitSelfSurface::OrdinaryForm { .. })
            && self.implicit_receiver_owns_method(name)
    }

    /// Whether a variable answers `name` as a value: a parameter or `Перем` of the
    /// body, an implicit local written in it, a module-level `Перем`, or an export
    /// variable of an application module.
    fn variable_holds_name(&mut self, name: &hir_def::Name) -> bool {
        self.body_declares_binding(name)
            || self.assigned_var_names.contains(&NormName::intern(name.as_str()))
            || self.get_resolver().resolve_module_variable(self.db, name).is_some()
            || self.global_read_export(name).is_some()
    }

    /// The last stop of the bare-call cascade: `Имя(...)` that no method of this
    /// module, no method of its implicit receiver, no export of a global common or
    /// application module and no platform global owns. BSL refuses to compile the
    /// WHOLE module around such a call, so silence here costs far more than a
    /// squiggle — but only a proven absence earns the verdict.
    ///
    /// Certainty is not decided a second time: `verdict` is the callee's own
    /// bare-name verdict (`classify_bare_name_miss`, recorded by
    /// [`Self::infer_path_name`] while this very call inferred the callee expression),
    /// or, when a variable answered that value read, the same miss classification
    /// asked directly ([`Self::bare_name_miss`]). A miss under ANY [`BareNameGap`] — an
    /// unread user global surface, a missing configuration root, a platform catalog
    /// that is Missing / Unverified / UnsupportedTarget — is `Indeterminate` and says
    /// nothing.
    ///
    /// The bare-name cascade knows nothing about the IMPLICIT receiver, and in an
    /// object, record-set or manager module that receiver owns a whole platform
    /// surface: `ЭтоНовый()`, `Записать()` in an object module, `Загрузить()` in a
    /// record-set module, `ПолучитьМакет()` in a report's object module, `Закрыть()`
    /// in a managed form module are all `ЭтотОбъект.<метод>()` written without the
    /// receiver. So it is cleared here, through the platform catalog the qualified
    /// spelling is judged by, and where the receiver exists but cannot be built the
    /// call keeps its silence. The callee's value read asks the same silence
    /// ([`Self::implicit_receiver_call_is_silent`]) before emitting `UnresolvedName`,
    /// so the two channels agree on the call and still disagree on a value read
    /// of that spelling.
    fn report_absent_bare_call(
        &mut self,
        name: &hir_def::Name,
        callee: ExprId,
        verdict: BareNameVerdict,
    ) {
        if name.is_missing() || verdict != BareNameVerdict::Absent {
            return;
        }
        if is_undocumented_platform_global(name.as_str()) || self.module_compiles_nowhere() {
            return;
        }
        // The platform compiles a module per environment and drops the branches that
        // environment rules out, so a call no environment of this body compiles cannot
        // fail the module — `#Если Клиент` inside a server-only form procedure is the
        // common shape.
        if self.in_uncompiled_branch {
            return;
        }
        // Shared with the callee's value read: a recognised method, or a
        // receiver whose surface cannot be produced. `Unreadable` is silence
        // without recognition — absence is not proven — and both channels must
        // share it, or `UnresolvedName` accuses a token this channel leaves alone.
        if self.implicit_receiver_call_is_silent(name) {
            return;
        }
        self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedBareCall {
            expr: callee,
            name: name.clone(),
        });
    }

    /// Infer the callee of a bare call. A path callee is marked so the value
    /// read does not emit `UnresolvedName` for a callee the call channel
    /// leaves undiagnosed; a nested read inside any other callee shape is not
    /// that callee and keeps the ordinary value diagnostic.
    fn infer_bare_call_callee(&mut self, callee: ExprId) -> TypeId {
        let is_path = matches!(self.body.expr(callee), Expr::Path(_));
        let previous = self.reading_bare_call_callee;
        if is_path {
            self.reading_bare_call_callee = true;
        }
        let ty = self.infer_expr(callee);
        self.reading_bare_call_callee = previous;
        ty
    }

    /// Whether a bare call of `name` is left undiagnosed because of this
    /// module's implicit receiver: the receiver owns the method, or it exists
    /// but its surface cannot be produced. `Unreadable` is not recognition;
    /// it is still silence, because absence is not proven.
    fn implicit_receiver_call_is_silent(&self, name: &hir_def::Name) -> bool {
        matches!(
            self.implicit_self_surface(),
            ImplicitSelfSurface::Unreadable | ImplicitSelfSurface::OrdinaryFormRead { .. }
        ) || self.implicit_receiver_owns_method(name)
    }

    /// Whether the call channel already recognises `name` as a method of this
    /// module's implicit receiver. `Unreadable` is not recognition: the
    /// surface cannot be produced, so this answers `false`.
    fn implicit_receiver_owns_method(&self, name: &hir_def::Name) -> bool {
        match self.implicit_self_surface() {
            ImplicitSelfSurface::Receiver(receiver_ty) => {
                crate::method_lookup::lookup_method_with_refinement(
                    self.db,
                    receiver_ty,
                    name,
                    None,
                )
                .is_some()
            }
            ImplicitSelfSurface::PlatformTypes(type_names) => {
                let data = bsl_platform::PlatformData::instance();
                type_names.iter().any(|ty| data.get_method(ty, name.as_str()).is_some())
            }
            ImplicitSelfSurface::OrdinaryForm { types, owner } => {
                let data = bsl_platform::PlatformData::instance();
                types.iter().any(|ty| data.get_method(ty, name.as_str()).is_some())
                    || self.form_owner_owns_method(owner.0, &owner.1, name)
            }
            ImplicitSelfSurface::None
            | ImplicitSelfSurface::Unreadable
            | ImplicitSelfSurface::OrdinaryFormRead { .. } => false,
        }
    }

    /// Whether the object an ordinary form belongs to provides `name` to the form's
    /// module: a method of the object's platform type, or an export the object module
    /// declares. An unread object module is not recognition and answers `false`; silence
    /// for absent-call verdicts comes from `implicit_self_surface_is_missing`.
    fn form_owner_owns_method(
        &self,
        mdo_type: bsl_metadata::MdoType,
        owner_name: &Name,
        name: &Name,
    ) -> bool {
        let receiver = self.db.mk_this_object(
            ConfigId::Root,
            MdoRefFacet::new(mdo_type, owner_name.as_str().to_string()),
        );
        if crate::method_lookup::lookup_method_with_refinement(self.db, receiver, name, None)
            .is_some()
        {
            return true;
        }
        match self.get_resolver().resolve_object_module_method(self.db, mdo_type, owner_name, name)
        {
            Ok(method) => method.is_export,
            Err(_) => false,
        }
    }

    /// See [`hir_def::ModuleMetadata::compiles_nowhere`].
    fn module_compiles_nowhere(&self) -> bool {
        let Some(module_id) = self.get_resolver().module_id() else {
            return false;
        };
        self.db.module_metadata(module_id).compiles_nowhere()
    }

    fn implicit_self_surface_has_bare_fields(&self) -> bool {
        use bsl_metadata::ModuleType;

        let module_type = self
            .get_resolver()
            .module_id()
            .map(|module_id| self.db.module_metadata(module_id).module_type);
        match (self.implicit_self_surface(), module_type) {
            (ImplicitSelfSurface::None, _) | (_, Some(ModuleType::Unknown)) | (_, None) => false,
            (ImplicitSelfSurface::Receiver(_), Some(ModuleType::ManagerModule)) => false,
            (ImplicitSelfSurface::Unreadable, Some(ModuleType::ManagerModule)) => false,
            (ImplicitSelfSurface::Receiver(_) | ImplicitSelfSurface::Unreadable, Some(_))
            | (
                ImplicitSelfSurface::PlatformTypes(_)
                | ImplicitSelfSurface::OrdinaryForm { .. }
                | ImplicitSelfSurface::OrdinaryFormRead { .. },
                Some(_),
            ) => true,
        }
    }

    /// What a bare name in this module implicitly hangs off — the value `ЭтотОбъект`
    /// denotes here.
    ///
    /// The match is on the module TYPE and therefore exhaustive on purpose: a new
    /// module kind must be classified deliberately, because getting it wrong in the
    /// `None` direction accuses correct code.
    ///
    /// `Unreadable` is the honest answer wherever a receiver exists but its surface
    /// cannot be produced: an ordinary form whose sidecar was not read (absent, stale,
    /// or rejected), or a form whose `Form.xml` failed to load. An ordinary form with a
    /// typed object main attribute uses `OrdinaryForm` (form types plus the main
    /// attribute's object and module exports); other ordinary forms with a read sidecar
    /// use `OrdinaryFormRead` (list, register, or `OwnOnly`).
    /// A managed form module sees no object module at all — the object lives on the
    /// server behind `РеквизитФормыВЗначение` — so its receiver is the form and the
    /// extension its main attribute mixes in, and nothing more.
    fn implicit_self_surface(&self) -> ImplicitSelfSurface {
        use bsl_metadata::ModuleType;

        let resolver = self.get_resolver();
        let Some(module_id) = resolver.module_id() else {
            return ImplicitSelfSurface::Unreadable;
        };
        let metadata = self.db.module_metadata(module_id);
        match metadata.module_type {
            ModuleType::CommonModule
            | ModuleType::ApplicationModule
            | ModuleType::ManagedApplicationModule
            | ModuleType::OrdinaryApplicationModule
            | ModuleType::SessionModule
            | ModuleType::ExternalConnectionModule
            | ModuleType::CommandModule
            | ModuleType::HTTPServiceModule
            | ModuleType::WebServiceModule
            | ModuleType::IntegrationServiceModule => ImplicitSelfSurface::None,

            ModuleType::ObjectModule => {
                match crate::this_object::resolve_this_object_owner(self.db, &resolver) {
                    Some((mdo_type, name)) => {
                        ImplicitSelfSurface::Receiver(self.db.mk_this_object(
                            ConfigId::Root,
                            MdoRefFacet::new(mdo_type, name.as_str().to_string()),
                        ))
                    }
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::ManagerModule => {
                match crate::this_object::resolve_this_manager_owner(self.db, &resolver) {
                    Some((mdo_type, name)) => {
                        ImplicitSelfSurface::Receiver(self.db.mk_this_manager(
                            ConfigId::Root,
                            MdoRefFacet::new(mdo_type, name.as_str().to_string()),
                        ))
                    }
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::RecordSetModule => {
                match crate::this_object::resolve_this_record_set_owner(self.db, &resolver)
                    .and_then(|(mdo_type, name)| {
                        Some((hir_def::ty::MetadataKind::record_set_kind_for(mdo_type)?, name))
                    }) {
                    Some((kind, name)) => ImplicitSelfSurface::Receiver(self.db.metadata_ref(
                        kind,
                        name.as_str().to_string(),
                        &RootConfigCtx,
                    )),
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::FormModule => match metadata.form.as_deref() {
                Some(form) if form.is_managed() => ImplicitSelfSurface::PlatformTypes(
                    crate::form_self::managed_form_self_types(form),
                ),
                // Without a read sidecar (absent, stale, rejected) nothing is known: no guess.
                Some(form) if form.is_ordinary() => {
                    if let Some(owner) = crate::form_self::ordinary_form_owner(form) {
                        ImplicitSelfSurface::OrdinaryForm {
                            types: crate::form_self::ordinary_form_self_types(),
                            owner,
                        }
                    } else if let Some(main) = crate::form_self::ordinary_form_read_main(form) {
                        ordinary_read_surface(main)
                    } else {
                        ImplicitSelfSurface::Unreadable
                    }
                }
                _ => ImplicitSelfSurface::Unreadable,
            },

            // Only a constant owns a value-manager module; its receiver is
            // `КонстантаМенеджерЗначения.<Имя>`.
            ModuleType::ValueManagerModule => {
                match crate::this_object::resolve_this_value_manager_owner(self.db, &resolver) {
                    Some(name) => ImplicitSelfSurface::Receiver(self.db.metadata_ref(
                        hir_def::ty::MetadataKind::ConstantValueManager,
                        name.as_str().to_string(),
                        &RootConfigCtx,
                    )),
                    None => ImplicitSelfSurface::Unreadable,
                }
            }

            ModuleType::Unknown => ImplicitSelfSurface::Unreadable,
        }
    }

    /// Resolves a call against the methods of the module being inferred, judges it
    /// against the caller's compilation directive and binds its arguments.
    ///
    /// `None` means the module declares no such method — what that means is the
    /// caller's decision: a bare name may still be a global function or a common
    /// module export, while a self-qualified receiver has no surface left.
    fn infer_local_method_call(
        &mut self,
        name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        let methods = self.find_reachable_local_methods(name);
        let method = methods.first().cloned().or_else(|| self.find_local_method(name))?;

        // Weaving-base fallbacks resolve into another file whose item tree does
        // not match `context_file_id` — the local directive check only makes
        // sense for true siblings.
        if method.id.module.file_id == self.context_file_id {
            let method_name = method.name.clone();
            let local_ids: Vec<hir_def::MethodKey> = if methods.is_empty() {
                vec![method.id.local_id]
            } else {
                methods
                    .iter()
                    .filter(|m| m.id.module.file_id == self.context_file_id)
                    .map(|m| m.id.local_id)
                    .collect()
            };
            self.check_local_callee_envs(callee, &method_name, &local_ids);
        }
        // In effective (`&ИзменениеИКонтроль`) inference, prefer the CHANGED
        // body's return over the base-keyed query, so inserted code that consumes
        // a changed sibling's result types correctly.
        let effective_ret = self.effective_local_return(method.id);
        let target_ids = if methods.is_empty() {
            vec![method.id]
        } else {
            methods.iter().map(|m| m.id).collect()
        };
        self.user_call_targets.insert(callee, target_ids);
        let sig =
            crate::method_resolution::materialise_signature_enriched(self.db, method.id, &method);
        let return_ty = effective_ret.unwrap_or_else(|| self.documented_return(method.id, sig.ret));
        let Ok(candidates) =
            crate::user_call_candidates::for_resolved_method(self.db, method.id, return_ty)
        else {
            return Some(self.db.unknown());
        };
        Some(self.record_candidate_call_arg_binding(callee, args, candidates))
    }

    /// `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` reaching this form module's own
    /// method: judged exactly as the equivalent bare call, plus the export rule —
    /// only exported methods are members of the form value. A non-exported one
    /// compiles, but 8.3.17 and 8.3.27 both fail the call at run time with «Метод
    /// объекта не обнаружен (Имя)», on the client and on the server alike. The call
    /// still resolves to the declaration, so navigation and argument checks keep
    /// working. `None` means the module declares no such method; whether that is a
    /// miss is the caller's decision.
    fn infer_form_self_call(
        &mut self,
        self_name: &hir_def::Name,
        method_name: &hir_def::Name,
        args: &[ExprId],
        callee: ExprId,
    ) -> Option<TypeId> {
        if self.find_local_method(method_name).is_some_and(|m| !m.is_export) {
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: callee,
                receiver_name: self_name.clone(),
                method_name: method_name.clone(),
                kind: UnresolvedMethodKind::SelfMethodNotExport,
            });
        }
        self.infer_local_method_call(method_name, args, callee)
    }

    /// The declaration a call to `name` from this module's own code reaches.
    fn find_local_method(
        &self,
        name: &hir_def::Name,
    ) -> Option<Arc<hir_def::module_interface::MethodDecl>> {
        // Weaving: a `&Вместо`/`&Перед`/`&После` interceptor calling a base
        // sibling that the extension does not define falls back to the paired
        // base module's declarations (the extension shadows the base).
        match &self.local_symbols {
            Some(symbols) => {
                symbols.find_method_shared(NormName::intern(name.as_str())).cloned().or_else(|| {
                    self.effective_extension
                        .and_then(|ext| self.db.interface_method_named(ext, name))
                })
            }
            None => {
                let module_id = hir_def::ModuleId::new(self.context_file_id);
                self.db.interface_method_named(module_id, name)
            }
        }
        .or_else(|| self.weaving_base.and_then(|base| self.db.interface_method_named(base, name)))
    }

    /// An ordinary symbol with a self name's spelling shadows the predefined
    /// meaning: a parameter, a `Перем` in a compatible compile environment,
    /// an assignment target, or a user method. Typing such a receiver as the
    /// module's own object or form would invent members it does not have.
    fn self_name_is_shadowed(
        &self,
        name: &hir_def::Name,
        resolver: &Resolver,
        body_owner_shadows: bool,
    ) -> bool {
        body_owner_shadows
            || matches!(
                resolver.resolve_name(self.db, name),
                Some(
                    hir_def::resolver::Resolution::Method(_)
                        | hir_def::resolver::Resolution::Variable(_)
                )
            )
    }

    /// The receiver is the form module's own self reference, written literally.
    ///
    /// The test is on the spelling, not on the inferred type: a parameter or
    /// variable that merely holds a `ФормаКлиентскогоПриложения` came from
    /// somewhere else, and resolving it against THIS module's methods would
    /// invent members it does not have.
    fn form_self_receiver_name(&mut self, base_id: ExprId) -> Option<hir_def::Name> {
        let Expr::Path(name) = self.body.expr(base_id) else { return None };
        let name = name.clone();
        if !is_self_name(&name.as_str().fold_lower()) {
            return None;
        }
        let resolver = self.get_resolver();
        let body_binding_shadows = self.body_binding_applies_at(&name, base_id);
        let body_assignment_shadows =
            !body_binding_shadows && self.body_local_assignment_applies_at(&name, base_id);
        if self.self_name_is_shadowed(
            &name,
            &resolver,
            body_binding_shadows || body_assignment_shadows,
        ) {
            return None;
        }
        let metadata = self.db.module_metadata(resolver.module_id()?);
        (metadata.module_type == bsl_metadata::ModuleType::FormModule && metadata.form.is_some())
            .then_some(name)
    }

    /// `static_receiver` — the call names the module directly
    /// (`Модуль.Метод()`), as opposed to a variable holding a module value
    /// (`М = ОбщегоНазначения.ОбщийМодуль(...); М.Метод()`). Flow-insensitive
    /// typing keeps only the LAST module assigned to such a variable, so
    /// accessibility verdicts against it would misfire on the common
    /// per-`#Если`-branch module selection idiom.
    fn infer_qualified_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        call_expr: ExprId,
        static_receiver: bool,
        suppress_unresolved: bool,
    ) -> TypeId {
        for arg in args {
            self.infer_expr(*arg);
        }

        let resolver = self.get_resolver();

        match method_resolution::resolve_qualified_call(
            self.db,
            module_name,
            method_name,
            &resolver,
        ) {
            Ok(resolution) => {
                if !resolution.is_export && !suppress_unresolved {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                        expr: call_expr,
                        receiver_name: module_name.clone(),
                        method_name: method_name.clone(),
                        kind: UnresolvedMethodKind::MethodNotExport,
                    });
                }

                if static_receiver && resolution.is_export {
                    self.check_common_module_callee_env(
                        call_expr,
                        Some(module_name),
                        resolution.method_id.module,
                    );
                }

                // `ОбщегоНазначения.ОбщийМодуль("Имя")` (in English
                // `Common.CommonModule("Name")` / `CommonUse.CommonModule("Name")`)
                // returns the named common module as a value. Its own inferred return is
                // uninformative — `Unknown` from `Вычислить`,
                // or `Undefined` because the real БСП body has an `Иначе Модуль = Неопределено`
                // arm that wins under flow-insensitive typing. Narrowing on either gives the
                // receiver a `CommonModule` type for member resolution / hover / completion,
                // without overriding a method that declares a genuinely useful return type.
                let mut return_ty =
                    self.documented_return(resolution.method_id, resolution.return_type);
                let uninformative_return = self.is_unknown(return_ty)
                    || (self.is_undefined(return_ty)
                        && !method_resolution::has_explicit_documented_return(
                            self.db,
                            resolution.method_id,
                        ));
                let mut named_by_argument = false;
                if uninformative_return
                    && !self.body.is_torn_expression(call_expr)
                    && !args.iter().any(|&arg| self.body.is_torn_expression(arg))
                    && hir_def::common_module_ref::is_common_module_accessor_call(
                        module_name,
                        method_name,
                    )
                {
                    if let Some(ty) = self.common_module_type_from_args(args) {
                        return_ty = ty;
                        named_by_argument = true;
                    }
                }
                // A module named by its argument is a known value, whatever the accessor's body
                // returns on its other paths.
                if !named_by_argument {
                    self.user_call_targets.insert(call_expr, vec![resolution.method_id]);
                }
                let Ok(candidates) = crate::user_call_candidates::for_resolved_method(
                    self.db,
                    resolution.method_id,
                    return_ty,
                ) else {
                    return self.db.unknown();
                };
                self.record_candidate_call_arg_binding(call_expr, args, candidates)
            }
            Err(kind) => {
                if matches!(kind, UnresolvedMethodKind::MethodNotFound) {
                    let source_root_id = self
                        .db
                        .file_source_root_input(self.context_file_id)
                        .source_root_id(self.db);
                    let module_in_workspace = self
                        .db
                        .module_index(source_root_id)
                        .resolve_common_module(module_name)
                        .is_some();

                    if !module_in_workspace {
                        if let crate::platform_global_lookup::PlatformGlobalLookup::Resolved {
                            ty: return_ty,
                            env,
                        } = crate::platform_global_lookup::try_resolve_platform_global_member(
                            self.db,
                            module_name,
                            method_name,
                        ) {
                            self.check_member_env(
                                call_expr,
                                method_name,
                                env,
                                EnvMemberKind::Method,
                            );
                            self.check_min_platform(call_expr, method_name, || {
                                crate::min_platform::global_member(
                                    module_name.as_str(),
                                    method_name.as_str(),
                                )
                            });
                            self.expr_types.insert(call_expr, self.db.unknown());
                            return return_ty;
                        }
                    }
                }

                // `BodyUnread` travels on: inference records the outcome it actually
                // reached, and whether an outcome is worth telling the user about is
                // the diagnostics layer's call, not this one's.
                if !suppress_unresolved {
                    self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                        expr: call_expr,
                        receiver_name: module_name.clone(),
                        method_name: method_name.clone(),
                        kind,
                    });
                }

                self.db.unknown()
            }
        }
    }

    /// Type of `ОбщийМодуль("Имя")` when the single argument is a plain (non-dotted) string
    /// literal naming a known common module: `Some(CommonModule{canonical_name})`. The dotted
    /// form (`"Справочники.Имя"`, a manager) and unknown names return `None`.
    fn common_module_type_from_args(&self, args: &[ExprId]) -> Option<TypeId> {
        let [arg] = args else {
            return None;
        };
        let Expr::Literal(Literal::String(literal)) = self.body.expr(*arg) else {
            return None;
        };
        if literal.contains('.') {
            return None;
        }
        let name = Name::new(literal);
        // Only narrow to a module visible from this file's configuration — the same guard the
        // resolver applies, so the type and later member resolution agree on one module rather
        // than typing against a source-root sibling hidden in the current config.
        if !self.get_resolver().user_common_module_exists(self.db, &name) {
            return None;
        }
        let canonical = self.canonical_common_module_name(&name)?;
        Some(self.db.common_module(canonical, ConfigId::Root))
    }

    /// The declared spelling of the common module `name`. A module declared without
    /// `Module.bsl` is absent from the path index; its declaration still carries it.
    fn canonical_common_module_name(&self, name: &Name) -> Option<String> {
        let source_root_id =
            self.db.file_source_root_input(self.context_file_id).source_root_id(self.db);
        self.db
            .module_index(source_root_id)
            .canonical_common_module_name(name)
            .map(str::to_string)
            .or_else(|| {
                self.db
                    .resolve_common_module(self.context_file_id, name.as_str())
                    .map(|cm| bsl_metadata::MdObject::name(cm.as_ref()).to_string())
            })
    }

    /// Whether a form attribute, ordinary-form surface member, or member of `ЭтотОбъект` owns
    /// `name`, shadowing any same-named common module or global on a bare receiver.
    fn implicit_self_surface_owns_name(
        &self,
        resolver: &hir_def::resolver::Resolver,
        name: &Name,
    ) -> bool {
        crate::form_attr::resolve_form_attribute(self.db, resolver, name).is_some()
            || crate::form_self::ordinary_form_surface_owns_name(self.db, resolver, name)
            || crate::this_object_attr::resolve_this_object_member(self.db, resolver, name)
                .is_some()
            || crate::this_object_attr::resolve_this_record_set_member(self.db, resolver, name)
                .is_some()
    }

    fn dispatch_bare_ident_field_call(
        &mut self,
        module_name: &Name,
        method_name: &Name,
        args: &[ExprId],
        root_expr: ExprId,
        call_expr: ExprId,
    ) -> BareReceiverDispatch {
        use hir_def::resolver::Resolution;

        let resolver = self.get_resolver();

        match resolver.resolve_name(self.db, module_name) {
            Some(Resolution::Local(_) | Resolution::Variable(_) | Resolution::Method(_)) => {
                return BareReceiverDispatch::Unhandled;
            }
            Some(Resolution::Builtin(_)) | None => {}
        }

        if self
            .body_owns_bare_name_at(module_name, root_expr, BareNameUse::ReadValue)
            .assigned_in_body
        {
            return BareReceiverDispatch::Unhandled;
        }

        // `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` in a form module whose form metadata is
        // not a readable managed form (binary `Form.bin`, or no form metadata at all) is a
        // self-reference to the module, not a module named `ЭтотОбъект`/`ЭтаФорма`. A user
        // method of this module is judged as in a managed form; any other name is a platform
        // form member we cannot enumerate, so stay silent instead of reporting the receiver
        // as an unresolved module.
        if is_self_name(&module_name.as_str().fold_lower())
            && resolver.module_id().is_some_and(|module_id| {
                self.db.module_metadata(module_id).module_type
                    == bsl_metadata::ModuleType::FormModule
            })
        {
            for arg in args {
                self.infer_expr(*arg);
            }
            let ret = self
                .infer_form_self_call(module_name, method_name, args, call_expr)
                .unwrap_or_else(|| self.db.unknown());
            return BareReceiverDispatch::Resolved(ret);
        }

        // A form attribute, ordinary-form surface member, or member of `ЭтотОбъект` shadows
        // common-module and global names for a bare receiver. An untyped member reaches this
        // dispatch as `Unknown` and must stay silent rather than be judged as a module name.
        if self.implicit_self_surface_owns_name(&resolver, module_name) {
            for arg in args {
                self.infer_expr(*arg);
            }
            return BareReceiverDispatch::Resolved(self.db.unknown());
        }

        if resolver.user_common_module_exists(self.db, module_name) {
            let arg_presence: Vec<bool> = args
                .iter()
                .map(|arg_id| !matches!(self.body.expr(*arg_id), Expr::Missing))
                .collect();

            if !self.in_manager_module() {
                self.push_inference_diagnostic(
                    InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                        expr: call_expr,
                        module: module_name.clone(),
                    },
                );
            }

            self.push_inference_diagnostic(
                InferenceDiagnostic::MissedRequiredParameterCommonModule {
                    expr: call_expr,
                    callee: method_name.clone(),
                    module: module_name.clone(),
                    args: arg_presence,
                },
            );

            return BareReceiverDispatch::Resolved(self.infer_qualified_call(
                module_name,
                method_name,
                args,
                call_expr,
                true,
                false,
            ));
        }

        // An exported variable of an application module is a user global, so it ranks
        // here exactly as on the bare-name read path: below a common module of the same
        // name, above platform globals. Its value is untyped, so a member called through
        // it is not this call site's to judge; the read of the receiver has already
        // checked the environments the variable is visible in.
        if self.global_read_export(module_name).is_some() {
            return BareReceiverDispatch::Unhandled;
        }

        // A manager module that calls one of its own methods through the object's
        // own name (`ОбъектМетаданных.Метод()`) is a redundant self-qualified
        // access — the method is reachable directly. The name denotes this
        // module's own manager, so the call itself is an ordinary manager-member
        // call: hand the receiver type back and let the one route judge it.
        if let Some((mdo_type, self_name)) =
            crate::this_object::resolve_this_manager_owner(self.db, &resolver)
        {
            if module_name.as_str().fold_lower() == self_name.as_str().fold_lower() {
                self.push_inference_diagnostic(
                    InferenceDiagnostic::RedundantAccessToObjectTwoLevel {
                        expr: call_expr,
                        module: module_name.clone(),
                    },
                );
                // The same type the collection-qualified chain produces for its
                // middle segment (`promote_collection_member`), so both spellings
                // resolve through one member lookup rather than two.
                return BareReceiverDispatch::Receiver(self.db.object_manager(
                    mdo_type,
                    self_name.as_str().to_string(),
                    &RootConfigCtx,
                ));
            }
        }

        match crate::platform_global_lookup::try_resolve_platform_global_member(
            self.db,
            module_name,
            method_name,
        ) {
            crate::platform_global_lookup::PlatformGlobalLookup::Resolved {
                ty: return_ty,
                env,
            } => {
                for arg in args {
                    self.infer_expr(*arg);
                }
                self.check_member_env(call_expr, method_name, env, EnvMemberKind::Method);
                self.check_min_platform(call_expr, method_name, || {
                    crate::min_platform::global_member(module_name.as_str(), method_name.as_str())
                });
                self.expr_types.insert(call_expr, self.db.unknown());
                return BareReceiverDispatch::Resolved(return_ty);
            }
            crate::platform_global_lookup::PlatformGlobalLookup::KnownContainerMissingMember => {
                for arg in args {
                    self.infer_expr(*arg);
                }
                self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                    expr: call_expr,
                    receiver_name: module_name.clone(),
                    method_name: method_name.clone(),
                    kind: UnresolvedMethodKind::MethodNotFound,
                });
                return BareReceiverDispatch::Resolved(self.db.unknown());
            }
            crate::platform_global_lookup::PlatformGlobalLookup::NotAContainer => {}
        }

        for arg in args {
            self.infer_expr(*arg);
        }
        let kind = if self.bare_name_verdicts.get(&root_expr) == Some(&BareNameVerdict::Absent) {
            UnresolvedMethodKind::ReceiverNameAbsent
        } else {
            UnresolvedMethodKind::ReceiverNotResolved
        };
        // Nothing typed the receiver, so no library module can be recognised by type
        // here. A security hotspot that goes quiet in that state is worse than one
        // judged by name, so the owner is matched by spelling here and only here.
        // Both unresolved verdicts qualify, and so does a receiver left silent below as
        // a possible form member: neither is evidence that the call is something else.
        if let Some(category) = guarded_module_call(module_name.as_str(), method_name.as_str()) {
            self.push_inference_diagnostic(InferenceDiagnostic::GuardedCall {
                expr: call_expr,
                category,
            });
        }
        // In a form module whose form metadata is not a readable managed form (binary
        // `Form.bin`, or no form metadata at all) the attribute list is unknown, so a bare
        // receiver that resolved to nothing above is most likely a form attribute, element
        // or the main object (`Объект`). Stay silent (untyped) instead of reporting it as an
        // unresolved module. A managed form with readable metadata keeps the precise check.
        let form_surface_unknown = resolver.module_id().is_some_and(|module_id| {
            let metadata = self.db.module_metadata(module_id);
            metadata.module_type == bsl_metadata::ModuleType::FormModule
                && !metadata.form.as_ref().is_some_and(|form| form.is_managed())
        });
        if !form_surface_unknown {
            self.push_inference_diagnostic(InferenceDiagnostic::UnresolvedMethodCall {
                expr: call_expr,
                receiver_name: module_name.clone(),
                method_name: method_name.clone(),
                kind,
            });
        }
        BareReceiverDispatch::Resolved(self.db.unknown())
    }

    fn resolve_constant_value_type(&self, mdo_name: &Name) -> Option<TypeId> {
        let mdo = self.db.resolve_metadata_object(
            self.context_file_id,
            bsl_metadata::MdoType::Constant,
            mdo_name.as_str(),
        )?;
        mdo.constant_type.as_ref().map(|attr| {
            let type_ref = hir_def::TypeRef::from_attribute_type(attr);
            TyLoweringContext::new().lower_type_ref_id(self.db, &type_ref)
        })
    }

    fn refine_constant_method(
        &self,
        mdo_name: &Name,
        method_name: &Name,
        return_ty: &mut TypeId,
        params: &mut [TypeId],
    ) {
        let lc = method_name.as_str().fold_lower();
        let is_get = lc == "получить" || lc == "get";
        let is_set = lc == "установить" || lc == "set";
        if !is_get && !is_set {
            return;
        }
        // The platform documents Получить/Установить with «Произвольный» — a
        // placeholder the constant's metadata makes precise, so both wildcard
        // lowerings (Unknown and the sticky Any) are refinable here.
        let is_wildcard = |id: TypeId| id == self.db.unknown() || id == self.db.any();
        let needs_override = (is_get && is_wildcard(*return_ty))
            || (is_set && params.first().is_some_and(|id| is_wildcard(*id)));
        if !needs_override {
            return;
        }
        let Some(value_ty) = self.resolve_constant_value_type(mdo_name) else {
            return;
        };
        if is_get {
            *return_ty = value_ty;
        } else if is_set {
            params[0] = value_ty;
        }
    }

    fn refine_constant_candidates(
        &self,
        mdo_name: &Name,
        method_name: &Name,
        candidates: &mut crate::call_resolution::CallCandidateSet,
    ) {
        for candidate in candidates.signatures_mut() {
            let mut params = candidate.params.iter().map(|param| param.ty).collect::<Vec<_>>();
            self.refine_constant_method(
                mdo_name,
                method_name,
                &mut candidate.return_ty,
                &mut params,
            );
            for (param, ty) in candidate.params.iter_mut().zip(params) {
                param.ty = ty;
            }
        }
    }
}

/// How the call holding `arg` passes it, as far as the resolved callee proves it; `None` is
/// unknown. Known only when the call settles on one callee: the unique candidate, or the sole
/// survivor whose argument types are undecided (an undocumented parameter leaves the selection
/// `Ambiguous`).
/// For a user method the answer is the `Знач` flag of the parameter at the
/// argument's position. For a platform callable it is the curated corpus's fact,
/// where silence means "by value" only inside a scope the corpus attests as
/// verified (decided once, when the snapshot is built) and "unknown" otherwise.
///
/// Free of `InferenceContext` so that a consumer holding only the bindings, such as the
/// argument diagnostics, reads the same verdict inference does.
pub(crate) fn argument_passing_of(
    db: &dyn HirDatabase,
    bindings: &[CallArgBinding],
    arg: ExprId,
) -> Option<bsl_platform::ParamPassing> {
    let (binding, position) = bindings.iter().find_map(|binding| {
        binding.args.iter().position(|a| *a == arg).map(|position| (binding, position))
    })?;
    argument_passing_in_binding_for_db(db, binding, position)
}

pub(crate) fn argument_passing_in_binding_for_db(
    db: &dyn HirDatabase,
    binding: &CallArgBinding,
    position: usize,
) -> Option<bsl_platform::ParamPassing> {
    argument_passing_in_binding(binding, position, |method, pos| {
        user_param_passing(db, method, pos)
    })
}

fn argument_passing_in_binding(
    binding: &CallArgBinding,
    position: usize,
    user_passing: impl Fn(
        crate::call_resolution::UserMethodId,
        usize,
    ) -> Option<bsl_platform::ParamPassing>,
) -> Option<bsl_platform::ParamPassing> {
    use crate::call_resolution::{
        CallRejection, CallSelection, CandidateDisposition, CandidateRejection,
    };

    if let Some(candidate) = binding.candidate.resolution.selection.sole_candidate() {
        return signature_param_passing(binding, candidate, position, &user_passing);
    }
    if binding.candidate.resolution.selection != CallSelection::Rejected(CallRejection::Type) {
        return None;
    }
    // Pre-narrowing inference may reject a call solely on an unnarrowed argument type (e.g.
    // `СтрСоединить(Адреса, "; ")` where `Адреса` starts as `Неопределено`). Arity-matching
    // candidates rejected only on types still determine parameter passing when all agree.
    let mut consensus: Option<bsl_platform::ParamPassing> = None;
    for fact in binding.candidate.resolution.candidates.iter() {
        if !matches!(
            fact.disposition,
            CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible { .. })
        ) {
            continue;
        }
        let passing = signature_param_passing(binding, fact.id, position, &user_passing)?;
        match consensus {
            None => consensus = Some(passing),
            Some(prev) if prev == passing => {}
            Some(_) => return None,
        }
    }
    consensus
}

fn signature_param_passing(
    binding: &CallArgBinding,
    candidate: crate::call_resolution::CandidateId,
    position: usize,
    user_passing: &impl Fn(
        crate::call_resolution::UserMethodId,
        usize,
    ) -> Option<bsl_platform::ParamPassing>,
) -> Option<bsl_platform::ParamPassing> {
    use crate::call_resolution::{BuiltinCallableId, CandidateId};

    match candidate {
        CandidateId::User { method, .. } => user_passing(method, position),
        CandidateId::Platform { .. }
        | CandidateId::Builtin { callable: BuiltinCallableId::PlatformGlobal(_), .. } => {
            // Forwarded as it is: every consumer reads a variant it cannot name like `None`.
            binding
                .candidate
                .candidates
                .as_slice()
                .iter()
                .find(|signature| signature.id == candidate)
                .and_then(|signature| {
                    crate::call_resolution::parameter_at_position(signature, position)
                })
                .and_then(|param| param.passing)
        }
        _ => None,
    }
}

/// [`argument_passing_of`] as the code itself declares it: the `Знач` flag of a user method's
/// parameter, and `None` for any other callee. A platform callable's direction comes from the
/// help corpus; it settles whether the callee can rebind the local, but an uninitialized read
/// is reported only on the code's own declaration, so a local handed to a platform callable
/// stays unjudged and counts as initialized by the call. Whether the corpus facts join this
/// check is an open decision with its condition stated in #889.
pub(crate) fn declared_argument_passing_of(
    db: &dyn HirDatabase,
    bindings: &[CallArgBinding],
    arg: ExprId,
) -> Option<bsl_platform::ParamPassing> {
    match sole_callee_of_argument(bindings, arg)? {
        (_, position, crate::call_resolution::CandidateId::User { method, .. }) => {
            user_param_passing(db, method, position)
        }
        _ => None,
    }
}

fn sole_callee_of_argument(
    bindings: &[CallArgBinding],
    arg: ExprId,
) -> Option<(&CallArgBinding, usize, crate::call_resolution::CandidateId)> {
    let (binding, position) = bindings.iter().find_map(|binding| {
        binding.args.iter().position(|a| *a == arg).map(|position| (binding, position))
    })?;
    let candidate = binding.candidate.resolution.selection.sole_candidate()?;
    Some((binding, position, candidate))
}

fn user_param_passing(
    db: &dyn HirDatabase,
    method: crate::call_resolution::UserMethodId,
    position: usize,
) -> Option<bsl_platform::ParamPassing> {
    use bsl_platform::ParamPassing;

    let method_id = hir_def::MethodId::from(method);
    let mut passing: Option<ParamPassing> = None;
    let mut saw_live = false;
    let mut ordinal = 0u32;
    while let Some(decl) = db.interface_method(hir_def::MethodId {
        module: method_id.module,
        local_id: hir_def::MethodKey { name: method_id.local_id.name, ordinal },
    }) {
        ordinal += 1;
        if decl.preproc_contradiction {
            continue;
        }
        saw_live = true;
        let current = decl.params.get(position).map(|param| {
            if param.is_val {
                ParamPassing::ByVal
            } else {
                ParamPassing::ByRef
            }
        })?;
        match passing {
            None => passing = Some(current),
            Some(prev) if prev == current => {}
            Some(_) => return None,
        }
    }
    if saw_live {
        return passing;
    }
    let decl = db.interface_method(method_id)?;
    decl.params.get(position).map(|param| {
        if param.is_val {
            ParamPassing::ByVal
        } else {
            ParamPassing::ByRef
        }
    })
}

/// Whether help of the `served` release lists every type of the project's
/// `target` release. A set target needs a served release that is known and not
/// older: an unversioned corpus, or a target that does not parse, may be older
/// than the platform the project compiles on.
fn served_help_covers_target(served: Option<&str>, target: Option<&str>) -> bool {
    let Some(target) = target else {
        return true;
    };
    match (
        served.and_then(bsl_platform::PlatformVersion::parse_release),
        bsl_platform::PlatformVersion::parse_release(target),
    ) {
        (Some(served), Some(target)) => !target.release_newer_than(served),
        _ => false,
    }
}

fn const_eval_literal_index(expr: &Expr) -> Option<usize> {
    let Expr::Literal(Literal::Number(n)) = expr else {
        return None;
    };
    let f = n.into_inner();
    if !f.is_finite() || f < 0.0 || f.fract() != 0.0 {
        return None;
    }
    Some(f as usize)
}

/// The base `Expr::Path` of an assignment target: the target itself, or the
/// root of its `Index` chain (`Н[…][…] = …`). A field anywhere in the chain
/// leaves no base.
pub(crate) fn assignment_target_base(body: &Body, target: ExprId) -> Option<(ExprId, &Name)> {
    match body.expr(target) {
        Expr::Path(name) => Some((target, name)),
        Expr::Index { base, .. } => assignment_target_base(body, ExprId::from_idx(*base)),
        _ => None,
    }
}

/// Spellings that denote the module's own object or form, both languages.
pub fn is_self_name(name_lower: &str) -> bool {
    matches!(name_lower, "этотобъект" | "thisobject" | "этаформа" | "thisform")
}

/// Что дал разбор голого имени в позиции получателя вызова.
enum BareReceiverDispatch {
    /// Имя не принадлежит ни одной поверхности разбора: получатель остаётся
    /// неизвестным, вызов разбирается дальше как есть.
    Unhandled,
    /// Вызов разобран здесь целиком, вместе со своими диагностиками.
    Resolved(TypeId),
    /// Имя обозначает тип, и вызов на нём — обычный вызов члена: судит его
    /// общий маршрут, а не отдельная ветка.
    Receiver(TypeId),
}

/// `Движения` / `RegisterRecords`, the document object's collection of record sets.
fn is_register_records_name(name: &str) -> bool {
    let name = name.fold_lower();
    name == "движения" || name == "registerrecords"
}

fn is_record_set_kind(kind: hir_def::ty::MetadataKind) -> bool {
    use hir_def::ty::MetadataKind;
    matches!(
        kind,
        MetadataKind::InformationRegisterRecordSet
            | MetadataKind::AccumulationRegisterRecordSet
            | MetadataKind::AccountingRegisterRecordSet
            | MetadataKind::CalculationRegisterRecordSet
    )
}

fn is_missing_method_name_diagnostic(diag: &InferenceDiagnostic) -> bool {
    matches!(
        diag,
        InferenceDiagnostic::UnresolvedMethodCall {
            method_name,
            kind: UnresolvedMethodKind::MethodNotFound
                | UnresolvedMethodKind::MethodNotExport
                | UnresolvedMethodKind::SelfMethodNotExport,
            ..
        } if method_name.is_missing()
    )
}

fn receiver_display_name(db: &dyn TypeKernelDb, receiver_ty: TypeId) -> Option<hir_def::Name> {
    match db.lookup_type(receiver_ty) {
        TypeKind::MetadataRef(facet) => {
            let plural = mdo_kind_to_receiver_label(facet.kind)?;
            Some(hir_def::Name::new(&format!("{}.{}", plural, facet.name.as_str())))
        }
        TypeKind::ThisObject { owner, .. } => {
            let kind = hir_def::ty::MetadataKind::object_kind_for(owner.mdo_type)?;
            let label = mdo_kind_to_receiver_label(kind)?;
            Some(hir_def::Name::new(&format!("{}.{}", label, owner.name.as_str())))
        }
        TypeKind::ThisManager { owner, .. } => {
            let plural = mdo_receiver_label(owner.mdo_type)?;
            Some(hir_def::Name::new(&format!("{}.{}", plural, owner.name.as_str())))
        }
        TypeKind::ObjectManager(facet) => {
            let plural = mdo_receiver_label(facet.mdo)?;
            Some(hir_def::Name::new(&format!("{}.{}", plural, facet.name.as_str())))
        }
        TypeKind::FormData { kind: FormDataFacet::Collection, underlying: Some(underlying) } => {
            let plural = mdo_receiver_label(underlying.mdo_type)?;
            let name = &underlying.name;
            Some(hir_def::Name::new(&format!("{}.{}", plural, name.as_str())))
        }
        // A value table held by the form (a form attribute or an object attribute of
        // that type): its methods are the closed set of the form collection on both
        // sides, so a value-table-only one (`ВыгрузитьКолонку`, `Свернуть`) fails at
        // run time as on any other known receiver.
        TypeKind::FormData { kind: FormDataFacet::Collection, underlying: None } => {
            Some(hir_def::Name::new("ДанныеФормыКоллекция"))
        }
        _ => None,
    }
}

/// How a diagnostic names an object of this kind before the dot: the manager
/// collection where there is one, the bare platform type where there is none.
/// An external object has no collection, and a receiver without a label would
/// silence the diagnostic rather than degrade its wording.
fn mdo_receiver_label(mdo: bsl_metadata::MdoType) -> Option<&'static str> {
    mdo.russian_plural().or_else(|| {
        hir_def::ty::MetadataKind::object_kind_for(mdo)?
            .bare_platform_type_names()
            .map(|(russian, _)| russian)
    })
}

/// A value (an object, a reference, a record set, a record manager, a value manager) is
/// named by its own platform type, as hover shows it: the manager collection
/// (`РегистрыНакопления.<Имя>`) is a different value, and naming it sends the reader to
/// a manager access the code does not have.
fn mdo_kind_to_receiver_label(kind: hir_def::ty::MetadataKind) -> Option<&'static str> {
    use hir_def::ty::MetadataKind;
    let mdo = match kind {
        MetadataKind::CatalogObject
        | MetadataKind::CatalogRef
        | MetadataKind::DocumentObject
        | MetadataKind::DocumentRef
        | MetadataKind::EnumRef
        | MetadataKind::TaskRef
        | MetadataKind::TaskObject
        | MetadataKind::BusinessProcessRef
        | MetadataKind::BusinessProcessObject
        | MetadataKind::DataProcessorObject
        | MetadataKind::ReportObject
        | MetadataKind::ExternalDataProcessorObject
        | MetadataKind::ExternalReportObject
        | MetadataKind::ConstantValueManager
        | MetadataKind::QueueMessage
        | MetadataKind::ExchangePlanRef
        | MetadataKind::ExchangePlanObject
        | MetadataKind::ChartOfAccountsRef
        | MetadataKind::ChartOfAccountsObject
        | MetadataKind::ChartOfCharacteristicTypesRef
        | MetadataKind::ChartOfCharacteristicTypesObject
        | MetadataKind::ChartOfCalculationTypesRef
        | MetadataKind::ChartOfCalculationTypesObject
        | MetadataKind::InformationRegisterRecordManager
        | MetadataKind::InformationRegisterRecordSet
        | MetadataKind::AccumulationRegisterRecordSet
        | MetadataKind::AccountingRegisterRecordSet
        | MetadataKind::CalculationRegisterRecordSet => {
            return Some(kind.display_label(base_db::Locale::Ru));
        }
        MetadataKind::InformationRegisterRef
        | MetadataKind::AccumulationRegisterRef
        | MetadataKind::AccountingRegisterRef
        | MetadataKind::CalculationRegisterRef
        | MetadataKind::InformationRegisterRecord
        | MetadataKind::AccumulationRegisterRecord
        | MetadataKind::AccountingRegisterRecord
        | MetadataKind::CalculationRegisterRecord => return None,
        MetadataKind::TabularSection { parent } | MetadataKind::TabularSectionRow { parent } => {
            parent
        }
        MetadataKind::RegisterDimension { .. }
        | MetadataKind::RegisterResource { .. }
        | MetadataKind::RegisterAttribute { .. }
        | MetadataKind::RegisterFilter { .. } => return None,
    };
    mdo_receiver_label(mdo)
}

#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<InferenceResult> {
    let file_id = file_id_input.file_id(db);
    let _p = tracing::info_span!("infer_query", ?file_id).entered();

    let module_id = hir_def::ModuleId { file_id };
    let module_bodies = db.module_bodies_ref(module_id);

    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    let fold_module_code = |result: &mut InferenceResult,
                            module_code: &ModuleCodeInferenceResult| {
        let owner = module_code.owner;
        result.expr_types_by_body.insert(owner, module_code.expr_types.clone());
        result.binding_types_by_body.insert(owner, module_code.binding_types.clone());
        result.var_types.extend(module_code.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, module_code.implicit_locals.clone());
        result.diagnostics.extend(module_code.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(module_code.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, module_code.query_facts.clone());
    };

    {
        let _bspan = tracing::info_span!("infer_query.body", kind = "module_code").entered();
        let module_code = db.infer_module_code_ref(file_id);
        fold_module_code(&mut result, module_code);
    }

    for (local_id, _body) in module_bodies.iter_bodies() {
        let _bspan = tracing::info_span!("infer_query.body", kind = "method").entered();
        let method_id = hir_def::MethodId { module: module_id, local_id };
        let method_input = MethodIdInput::new(db, method_id);
        let body_result = db.infer_method_ref(method_input);
        fold_body(&mut result, body_result);
    }

    info!(
        "type inference complete: {} bodies, {} var types, {} diagnostics",
        result.expr_types_by_body.len(),
        result.var_types.len(),
        result.diagnostics.len()
    );

    Arc::new(result)
}

/// Inference over the *effective* module of an `&ИзменениеИКонтроль` extension/base
/// pair. Mirrors [`infer_query`] but runs every body inline through
/// [`InferenceContext::new_effective`] — same-module method/variable lookups resolve
/// against the effective symbol tree (so `#Вставка` code sees base siblings), while
/// metadata / cross-module context belongs to the compiling extension. It deliberately does NOT
/// reuse `infer_method` / `infer_module_code`: those key on `ModuleId{base_file}` and
/// would collide with the base module's own cached inference.
#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_effective<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<InferenceResult> {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let _p = tracing::info_span!("infer_effective", ?base_file, ?ext_file).entered();

    let module_bodies = hir_def::effective_module::module_bodies_effective(db, eid);
    let interface = hir_def::effective_module::module_interface_effective(db, eid);

    // Only the `&ИзменениеИКонтроль` methods actually differ from the base module; every other
    // body is copied verbatim. A copied body's diagnostics are dropped by the orchestrator's
    // `#Вставка` remap, and its effective return equals the base return (identical body +
    // base-keyed sibling resolution), so `effective_returns` would hold exactly the value the
    // base fallback already yields for it. Restricting the returns pass and the fold of inferred
    // facts to the changed methods is therefore output-identical. The query facts are the one
    // exception: a loop in `#Вставка` reaches a query through a copied body too, in the same
    // logical module.
    let changed_ids = effective_changed_methods(db, eid);

    // Pass 1: infer each CHANGED method body once to capture its EFFECTIVE return type. A bare
    // same-module call to a `&ИзменениеИКонтроль` target must see its changed body's
    // return, not the base body's. Module code has no return, so only methods contribute.
    // This resolves one level of method→method return dependency; deeper chains keep the
    // base inference's same pragmatic bound (no panic, no infinite loop).
    let effective_returns = effective_method_returns(db, eid);

    // Pass 2: re-infer every body with the effective returns threaded in; these results are
    // authoritative (a changed method's call-expr types and diagnostics are now correct).
    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    if let Some(body) = module_bodies.module_code() {
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            None,
            interface.clone(),
            DefWithBodyId::ModuleCode,
            &Arc::new(body.clone()),
        );
        ctx.set_local_effective_returns(Arc::clone(&effective_returns));
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    for (local_id, body) in module_bodies.iter_bodies() {
        let changed = changed_ids.contains(&local_id);
        let owner = DefWithBodyId::Method(local_id);
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            changed.then_some(ext_file),
            interface.clone(),
            owner,
            &Arc::new(body.clone()),
        );
        ctx.set_local_effective_returns(Arc::clone(&effective_returns));
        ctx.infer_all();
        let body_result = ctx.finish();
        if changed {
            fold_body(&mut result, &body_result);
        } else {
            result.query_facts_by_body.insert(owner, body_result.query_facts);
        }
    }

    Arc::new(result)
}

/// The `&ИзменениеИКонтроль` methods the effective module actually changes. Extracted so
/// effective inference and the effective notification projection agree on which bodies
/// run in the extension's context.
#[salsa::tracked(lru = 256, returns(clone))]
pub fn effective_changed_methods<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<FxHashSet<hir_def::MethodKey>> {
    Arc::new(hir_def::effective_module::changed_method_keys(db, eid))
}

/// The changed methods' effective return types. Shared by [`infer_effective`] and the
/// effective notification projection so the first pass is reasoned about once.
#[salsa::tracked(lru = 256, returns(clone))]
pub fn effective_method_returns<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
) -> Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>> {
    effective_method_returns_with_query_facts(db, eid, false, 0)
}

fn effective_method_returns_with_query_facts<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
    defer_query_facts: bool,
    work_limit: usize,
) -> Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>> {
    effective_method_returns_and_incompleteness(db, eid, defer_query_facts, work_limit).0
}

// shortcut: single pass over changed methods only (matching the base one-level return bound);
// propagating open results across unchanged wrappers and changed-body recursion is tracked in #1225.
fn effective_method_returns_and_incompleteness<'db>(
    db: &'db dyn HirDatabase,
    eid: EffectiveModuleId<'db>,
    defer_query_facts: bool,
    work_limit: usize,
) -> (Arc<FxHashMap<hir_def::MethodKey, EffectiveReturn>>, bool, usize) {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let base_module = hir_def::ModuleId::new(base_file);
    let bodies = hir_def::effective_module::module_bodies_effective(db, eid);
    let interface = hir_def::effective_module::module_interface_effective(db, eid);
    let changed = effective_changed_methods(db, eid);
    let mut returns = FxHashMap::default();
    let mut incomplete = false;
    let mut spent = 0usize;
    let mut remaining = work_limit;
    for (local_id, body) in bodies.iter_bodies() {
        if !changed.contains(&local_id) {
            continue;
        }
        let mut ctx = InferenceContext::new_effective(
            db,
            base_file,
            Some(ext_file),
            interface.clone(),
            DefWithBodyId::Method(local_id),
            &Arc::new(body.clone()),
        );
        if defer_query_facts {
            ctx.defer_query_facts();
            ctx.defer_reaching_definitions_with_limit(remaining);
        }
        ctx.infer_all();
        let result = ctx.finish();
        incomplete |= result.reaching_defs_incomplete;
        spent = spent.saturating_add(result.reaching_defs_work_spent);
        remaining = remaining.saturating_sub(result.reaching_defs_work_spent);
        let ty = body_return_type(db, &result);
        let method_id = hir_def::MethodId { module: base_module, local_id };
        let open = result.open_result
            && !crate::method_resolution::documented_return_decides(db, method_id);
        if ty != db.unknown() || open {
            returns.insert(local_id, EffectiveReturn { ty, open });
        }
    }
    (Arc::new(returns), incomplete, spent)
}

/// Inference for one effective body with the shared return threading applied. Projections
/// that need per-body facts [`infer_effective`] folds away read it, so no consumer
/// re-derives the effective context.
pub fn infer_effective_owner(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
) -> InferOwnerResult {
    infer_effective_owner_with_query_facts(db, eid, owner, body, false, 0)
}

/// The effective body inference a notification projection needs. Query facts are
/// deferred because they would solve reaching definitions outside the projection's
/// budget; the result marks them incomplete. Ordinary inference keeps the full path.
pub(crate) fn infer_effective_owner_for_notify(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    work_limit: usize,
) -> InferOwnerResult {
    infer_effective_owner_with_query_facts(db, eid, owner, body, true, work_limit)
}

fn infer_effective_owner_with_query_facts(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    defer_query_facts: bool,
    work_limit: usize,
) -> InferOwnerResult {
    let base_file = eid.base_file(db);
    let ext_file = eid.ext_file(db);
    let changed = effective_changed_methods(db, eid);
    let ext = match owner {
        DefWithBodyId::Method(local_id) if changed.contains(&local_id) => Some(ext_file),
        _ => None,
    };
    let interface = hir_def::effective_module::module_interface_effective(db, eid);
    let mut ctx = InferenceContext::new_effective(
        db,
        base_file,
        ext,
        interface,
        owner,
        &Arc::new(body.clone()),
    );
    let (returns, returns_incomplete, returns_spent) = if defer_query_facts {
        effective_method_returns_and_incompleteness(db, eid, true, work_limit)
    } else {
        (effective_method_returns(db, eid), false, 0)
    };
    ctx.set_local_effective_returns(returns);
    ctx.routed_env = Some(effective_body_env(db, eid, owner));
    if defer_query_facts {
        ctx.defer_query_facts();
        ctx.defer_reaching_definitions_with_limit(work_limit.saturating_sub(returns_spent));
        ctx.account_reaching_defs_work(returns_spent, returns_incomplete);
    }
    ctx.infer_all();
    finish_owner_inference(owner, ctx.finish())
}

fn finish_owner_inference(owner: DefWithBodyId, result: BodyInferenceResult) -> InferOwnerResult {
    match owner {
        DefWithBodyId::Method(_) => InferOwnerResult::Method(Arc::new(result)),
        DefWithBodyId::ModuleCode => {
            InferOwnerResult::ModuleCode(Arc::new(ModuleCodeInferenceResult::from_body(result)))
        }
    }
}

/// Routed inference disables ordinary availability checks. Both projections
/// still need the same source declaration, but notifications deliberately
/// consider clients that the current compilation configuration may exclude.
#[derive(Clone, Copy)]
struct RoutedEnv {
    without_form: bool,
    notify_definite: hir_def::execution_env::EnvFlags,
    notify_possible: hir_def::execution_env::EnvFlags,
    configured: Option<ModeMasks>,
}

impl RoutedEnv {
    const UNKNOWN: Self = Self {
        without_form: false,
        notify_definite: hir_def::execution_env::EnvFlags::EMPTY,
        notify_possible: hir_def::execution_env::EnvFlags::ALL,
        configured: None,
    };

    fn for_declaration(
        db: &dyn HirDatabase,
        module: hir_def::ModuleId,
        declaration: Option<&hir_def::MethodDecl>,
    ) -> Self {
        use hir_def::execution_env::{self, EnvFlags};
        let metadata = db.module_metadata(module);
        let options = crate::method_environment::notify_env_options();
        let configured = crate::method_environment::possible_declaration_env(
            db,
            module.file_id,
            &metadata,
            declaration,
            &db.env_options_for_file(module.file_id),
        );
        let Some(decl) = declaration else {
            return Self {
                without_form: false,
                notify_definite: execution_env::module_code_env(&metadata, &options),
                notify_possible: execution_env::possible_module_code_env(&metadata, &options),
                configured: configured.map(|env| [env; 2]),
            };
        };
        if decl.preproc_contradiction {
            return Self {
                without_form: false,
                notify_definite: EnvFlags::EMPTY,
                notify_possible: EnvFlags::EMPTY,
                configured: Some([EnvFlags::EMPTY; 2]),
            };
        }
        let possible = decl.preproc_env | decl.preproc_undecided;
        Self {
            without_form: !crate::method_environment::method_has_form_context(Some(decl)),
            notify_definite: execution_env::body_env(&metadata, &decl.directives, &options)
                & decl.preproc_env,
            notify_possible: execution_env::possible_body_env(
                &metadata,
                &decl.directives,
                &options,
            ) & possible,
            configured: configured.map(|env| decl.preproc_modes.possible.map(|mask| env & mask)),
        }
    }
}

fn effective_body_env(
    db: &dyn HirDatabase,
    eid: EffectiveModuleId<'_>,
    owner: DefWithBodyId,
) -> RoutedEnv {
    let module = hir_def::ModuleId::new(eid.base_file(db));
    match owner {
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module, local_id };
            let interface = hir_def::effective_module::module_interface_effective(db, eid);
            let Some(declaration) = interface.find_method_by_id(method) else {
                return RoutedEnv::UNKNOWN;
            };
            RoutedEnv::for_declaration(db, module, Some(declaration))
        }
        DefWithBodyId::ModuleCode => RoutedEnv::for_declaration(db, module, None),
    }
}

fn weaving_body_env(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    facts: &WeavingProceedFacts,
    owner: DefWithBodyId,
) -> RoutedEnv {
    let ext_file = wid.ext_file(db);
    let base_file = wid.base_file(db);
    let base_module = hir_def::ModuleId::new(base_file);
    let ext_module = hir_def::ModuleId::new(ext_file);
    let DefWithBodyId::Method(local_id) = owner else {
        return RoutedEnv::for_declaration(db, ext_module, None);
    };

    let ext_method = hir_def::MethodId { module: ext_module, local_id };
    let Some(ext_declaration) = db.interface_method(ext_method) else {
        return RoutedEnv::UNKNOWN;
    };
    let Some(interception) = facts.interceptions.get(&local_id) else {
        return RoutedEnv::for_declaration(db, ext_module, Some(&ext_declaration));
    };
    let ext_possible = ext_declaration.preproc_env | ext_declaration.preproc_undecided;
    let declarations =
        db.module_interface_ref(base_module).find_methods(&Name::new(&interception.target));
    let Some((first, rest)) = declarations.split_first() else {
        return RoutedEnv::UNKNOWN;
    };
    let base = RoutedEnv::for_declaration(db, base_module, Some(first));
    // Notification availability follows the selected declaration as before;
    // a forwarded write can reach any compiled variant of the same target.
    let mut configured = base.configured;
    let ext_modes = ext_declaration.preproc_modes.possible;
    let may_have_form = |env: RoutedEnv| {
        !env.without_form
            && env
                .configured
                .is_none_or(|masks| masks.into_iter().zip(ext_modes).any(|(a, b)| a.intersects(b)))
    };
    let mut without_form = !may_have_form(base);
    for decl in rest {
        let other = RoutedEnv::for_declaration(db, base_module, Some(decl));
        configured = configured.zip(other.configured).map(|(a, b)| [a[0] | b[0], a[1] | b[1]]);
        without_form &= !may_have_form(other);
    }
    RoutedEnv {
        without_form,
        notify_definite: base.notify_definite & ext_declaration.preproc_env,
        notify_possible: base.notify_possible & ext_possible,
        configured: configured.map(|env| [env[0] & ext_modes[0], env[1] & ext_modes[1]]),
    }
}

/// The `ПродолжитьВызов` facts of a weaving extension module: the base method return and
/// arity per interceptor, plus every recognized interception by the extension method's
/// local id. Built in one pass over the module's methods and shared by [`infer_weaving`]
/// and the weaving notification projection, whose per-body environment reads the index
/// instead of rescanning the declarations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WeavingProceedFacts {
    pub(crate) returns: FxHashMap<hir_def::MethodKey, TypeId>,
    pub(crate) arities: FxHashMap<hir_def::MethodKey, (usize, usize)>,
    pub(crate) interceptions: FxHashMap<hir_def::MethodKey, Interception>,
    /// The base method each around interceptor wraps. A notify projection computes
    /// its return later, against the projection's shared remaining budget.
    pub(crate) base_methods: FxHashMap<hir_def::MethodKey, hir_def::MethodId>,
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn weaving_proceed_facts<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
) -> Arc<WeavingProceedFacts> {
    weaving_proceed_facts_impl(db, wid, false)
}

#[salsa::tracked(lru = 256, returns(clone))]
pub(crate) fn weaving_proceed_facts_for_notify<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
) -> Arc<WeavingProceedFacts> {
    weaving_proceed_facts_impl(db, wid, true)
}

fn weaving_proceed_facts_impl<'db>(
    db: &'db dyn HirDatabase,
    wid: WeavingModuleId<'db>,
    defer_inference: bool,
) -> Arc<WeavingProceedFacts> {
    let ext_file = wid.ext_file(db);
    let base_module = hir_def::ModuleId::new(wid.base_file(db));
    let ext_module = hir_def::ModuleId::new(ext_file);
    let ext_symbols = db.symbol_tree_ref(ext_module);
    let base_symbols = db.symbol_tree_ref(base_module);
    let ext_parse = db.parse(ext_file);
    let mut facts = WeavingProceedFacts::default();
    for method in ext_symbols.methods() {
        let Some(node) = method.syntax_node(&ext_parse) else {
            continue;
        };
        let Some(interception) = hir_def::weaving::interceptor_target(&node) else {
            continue;
        };
        facts.interceptions.insert(method.id.local_id, interception.clone());
        if interception.kind != hir_def::weaving::InterceptionKind::Around {
            continue;
        }
        let Some(base_method) = base_symbols.find_method(&Name::new(&interception.target)) else {
            continue;
        };
        facts.base_methods.insert(method.id.local_id, base_method.id);
        // `required` mirrors `FunctionSignature::required_count`: one past the last
        // non-defaulted parameter (defaults are trailing in well-formed BSL).
        let total = base_method.params.len();
        let required = base_method.params.iter().rposition(|p| !p.has_default).map_or(0, |i| i + 1);
        facts.arities.insert(method.id.local_id, (required, total));

        if defer_inference || crate::method_graph::return_type_depth_exceeded() {
            continue;
        }
        let base_input = hir_def::MethodIdInput::new(db, base_method.id);
        let ret = crate::method_graph::method_return_type_query(db, base_input);
        if ret != db.unknown() && ret != db.undefined() {
            facts.returns.insert(method.id.local_id, ret);
        }
    }
    Arc::new(facts)
}

/// A base method's return type for a notify projection: its ordinary inference
/// would run the reaching-definitions solve the projection is metering, so this
/// runs a context that defers both query facts and reaching definitions.
fn method_return_type_with_deferred_inference(
    db: &dyn HirDatabase,
    method: MethodIdInput<'_>,
    work_limit: usize,
) -> (TypeId, bool, usize) {
    let body = db.method_body_ref(method);
    let mut ctx = InferenceContext::new_for_method(db, method, body);
    ctx.defer_query_facts();
    ctx.defer_reaching_definitions_with_limit(work_limit);
    ctx.infer_all();
    let result = ctx.finish();
    let incomplete = result.reaching_defs_incomplete;
    let spent = result.reaching_defs_work_spent;
    (body_return_type(db, &result), incomplete, spent)
}

/// Inference for one extension body under weaving, with the shared `ПродолжитьВызов`
/// facts applied. Read by projections that need the per-body facts `infer_weaving` folds
/// away.
pub fn infer_weaving_owner(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
) -> InferOwnerResult {
    infer_weaving_owner_with_query_facts(db, wid, owner, body, false, 0)
}

/// The weaving body inference a notification projection needs. See
/// [`infer_effective_owner_for_notify`] for why query facts are deferred.
pub(crate) fn infer_weaving_owner_for_notify(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    work_limit: usize,
) -> InferOwnerResult {
    infer_weaving_owner_with_query_facts(db, wid, owner, body, true, work_limit)
}

fn infer_weaving_owner_with_query_facts(
    db: &dyn HirDatabase,
    wid: WeavingModuleId<'_>,
    owner: DefWithBodyId,
    body: &Body,
    defer_query_facts: bool,
    work_limit: usize,
) -> InferOwnerResult {
    let ext_file = wid.ext_file(db);
    let base_module = hir_def::ModuleId::new(wid.base_file(db));
    let facts = if defer_query_facts {
        weaving_proceed_facts_for_notify(db, wid)
    } else {
        weaving_proceed_facts(db, wid)
    };

    let mut base_return = None;
    let mut base_incomplete = false;
    let mut base_spent = 0usize;
    if defer_query_facts {
        if let DefWithBodyId::Method(local_id) = owner {
            if let Some(&base_method) = facts.base_methods.get(&local_id) {
                let base_input = hir_def::MethodIdInput::new(db, base_method);
                let (ret, incomplete, spent) =
                    method_return_type_with_deferred_inference(db, base_input, work_limit);
                base_return = (ret != db.unknown() && ret != db.undefined()).then_some(ret);
                base_incomplete = incomplete;
                base_spent = spent;
            }
        }
    }

    let mut ctx =
        InferenceContext::new_weaving(db, ext_file, base_module, owner, &Arc::new(body.clone()));
    ctx.routed_env = Some(weaving_body_env(db, wid, &facts, owner));
    if defer_query_facts {
        ctx.defer_query_facts();
        ctx.defer_reaching_definitions_with_limit(work_limit.saturating_sub(base_spent));
        ctx.account_reaching_defs_work(base_spent, base_incomplete);
    }
    if let DefWithBodyId::Method(local_id) = owner {
        ctx.proceed_base = facts.base_methods.get(&local_id).copied();
        if let Some(ret) = base_return.or_else(|| facts.returns.get(&local_id).copied()) {
            ctx.set_proceed_return(ret);
        }
        if let Some(&(required, total)) = facts.arities.get(&local_id) {
            ctx.set_proceed_arity(required, total);
        }
    }
    ctx.infer_all();
    finish_owner_inference(owner, ctx.finish())
}

/// Whether a bare call name is the platform `ПродолжитьВызов` / `ProceedWithCall` global, the
/// call that re-enters the original base method from a `&Вместо` interceptor. Mirrors the
/// recognition in `hir_def::body::lower::expr` (which is private there), folding the name to
/// lower so the bilingual case-insensitive spellings match.
fn is_proceed_with_call_name(name: &Name) -> bool {
    matches!(name.as_str().fold_lower().as_str(), "продолжитьвызов" | "proceedwithcall")
}

/// Categories whose verdict is drawn here rather than in lowering, because it
/// depends on who owns the name. The two surfaces keep separate lists: a
/// category is admitted to a surface only together with the projection that
/// reports it and with its own measure on a real configuration, and the lists
/// differ today — the file-system category has been measured on bare calls
/// alone, so a future library method of that category cannot slip onto the
/// qualified path by inheriting one shared list.
const QUALIFIED_GUARDED_CATEGORIES: &[SecurityCategory] = &[SecurityCategory::ExternalApp];
const BARE_GUARDED_CATEGORIES: &[SecurityCategory] =
    &[SecurityCategory::ExternalApp, SecurityCategory::FileSystem];

fn guarded_category(
    entry: &bsl_platform::security::SecurityEntry,
    admitted: &[SecurityCategory],
) -> Option<SecurityCategory> {
    admitted.contains(&entry.category).then_some(entry.category)
}

/// A method of a library common module, matched only under a declared owner.
fn guarded_module_call(receiver: &str, method: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry()
        .lookup_module_method(receiver, method)
        .and_then(|entry| guarded_category(entry, QUALIFIED_GUARDED_CATEGORIES))
}

/// A global-context method. Reachable only as a bare call: a qualified one names
/// something else that shares the spelling.
fn guarded_global_call(name: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry()
        .lookup_global(name)
        .and_then(|entry| guarded_category(entry, BARE_GUARDED_CATEGORIES))
}

/// Inference over an extension module's OWN bodies under *weaving* (`&Вместо` /
/// `&Перед` / `&После`). Unlike [`infer_effective`] there is no text splice: the
/// extension module keeps its native text and is inferred through
/// [`InferenceContext::new_weaving`], so a bare same-module call that targets a base
/// method resolves via the base fallback (no spurious `UnresolvedMethodCall`) while
/// configuration / metadata context stays the extension file. Single pass — the
/// changed-return threading of effective inference is a later increment.
#[salsa::tracked(lru = 256, heap_size = heap_estimate::inference_result_heap, returns(clone))]
pub fn infer_weaving<'db>(
    db: &'db dyn HirDatabase,
    wid: hir_def::weaving::WeavingModuleId<'db>,
) -> Arc<InferenceResult> {
    let ext_file = wid.ext_file(db);
    let base_file = wid.base_file(db);
    let _p = tracing::info_span!("infer_weaving", ?ext_file, ?base_file).entered();

    let base_module = hir_def::ModuleId::new(base_file);
    let ext_module = hir_def::ModuleId::new(ext_file);
    let module_bodies = db.module_bodies_ref(ext_module);

    // A `&Вместо("M")` interceptor's body may call `ПродолжитьВызов(...)` to re-enter the
    // original base method `M`. The shared facts carry, per ext method `local_id`: (a) `M`'s
    // return type so the call types as `M`'s result, and (b) `M`'s arity `(required, total)` so
    // the call is validated as a call to `M`. `&Перед`/`&После` carry no `ПродолжитьВызов`, so
    // they are skipped. See [`weaving_proceed_facts`].
    let proceed = weaving_proceed_facts(db, wid);

    let mut result = InferenceResult::default();

    let fold_body = |result: &mut InferenceResult, body_result: &BodyInferenceResult| {
        let owner = body_result.owner;
        result.expr_types_by_body.insert(owner, body_result.expr_types.clone());
        result.binding_types_by_body.insert(owner, body_result.binding_types.clone());
        result.var_types.extend(body_result.var_types.iter().map(|(k, v)| (k.clone(), *v)));
        result.implicit_locals_by_body.insert(owner, body_result.implicit_locals.clone());
        result.diagnostics.extend(body_result.diagnostics.iter().map(|d| (owner, d.clone())));
        result.call_arg_bindings.extend(body_result.call_arg_bindings.iter().cloned());
        result.query_facts_by_body.insert(owner, body_result.query_facts.clone());
    };

    if let Some(body) = module_bodies.module_code() {
        let mut ctx = InferenceContext::new_weaving(
            db,
            ext_file,
            base_module,
            DefWithBodyId::ModuleCode,
            &Arc::new(body.clone()),
        );
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    for (local_id, body) in module_bodies.iter_bodies() {
        let mut ctx = InferenceContext::new_weaving(
            db,
            ext_file,
            base_module,
            DefWithBodyId::Method(local_id),
            &Arc::new(body.clone()),
        );
        if let Some(ret) = proceed.returns.get(&local_id) {
            ctx.set_proceed_return(*ret);
        }
        if let Some(&(required, total)) = proceed.arities.get(&local_id) {
            ctx.set_proceed_arity(required, total);
        }
        ctx.infer_all();
        fold_body(&mut result, &ctx.finish());
    }

    Arc::new(result)
}

/// A method body's inferred return type: the union of its non-`Unknown` return-expression
/// types (mirrors `method_graph::method_return_type_query`, reused here so effective
/// inference can capture a changed method's return without the base-keyed query).
fn body_return_type(db: &dyn HirDatabase, body_result: &BodyInferenceResult) -> TypeId {
    let unknown = db.unknown();
    let tys: Vec<TypeId> = body_result
        .return_expr_ids
        .iter()
        .filter_map(|id| body_result.expr_types.get(id).copied())
        .filter(|t| *t != unknown)
        .collect();
    if tys.is_empty() {
        unknown
    } else {
        db.union(tys)
    }
}

#[salsa::tracked(lru = 1024, heap_size = heap_estimate::module_code_inference_result_heap, returns(ref))]
pub fn infer_module_code_query<'db>(
    db: &'db dyn HirDatabase,
    file_id_input: FileIdInput<'db>,
) -> Arc<ModuleCodeInferenceResult> {
    let file_id = file_id_input.file_id(db);
    let _p = tracing::info_span!("infer_module_code_query", ?file_id).entered();

    let module_id = hir_def::ModuleId { file_id };
    let module_bodies = db.module_bodies_ref(module_id);

    let Some(body) = module_bodies.module_code_arc() else {
        return Arc::new(ModuleCodeInferenceResult::default());
    };

    let mut ctx = InferenceContext::new_for_module_code(db, file_id, body);
    ctx.infer_all();
    let body_result = ctx.finish();
    Arc::new(ModuleCodeInferenceResult::from_body(body_result))
}

pub fn type_of_expr_query(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    expr: ExprId,
) -> TypeId {
    infer_owner(db, file_id, owner).type_id_of_expr(expr).unwrap_or_else(|| db.unknown())
}

pub(crate) fn set_infer_lru_capacities(
    db: &mut dyn HirDatabase,
    file_cap: usize,
    module_code_cap: usize,
    aux_cap: usize,
) {
    infer_query::set_lru_capacity(db, file_cap);
    infer_effective::set_lru_capacity(db, file_cap);
    infer_weaving::set_lru_capacity(db, file_cap);
    infer_module_code_query::set_lru_capacity(db, module_code_cap);
    effective_changed_methods::set_lru_capacity(db, aux_cap);
    effective_method_returns::set_lru_capacity(db, aux_cap);
    weaving_proceed_facts::set_lru_capacity(db, aux_cap);
    weaving_proceed_facts_for_notify::set_lru_capacity(db, aux_cap);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_types::testing::InMemoryDb;

    #[test]
    fn deferred_reaching_defs_work_cancels_every_interval() {
        let remaining = std::cell::Cell::new(1_000usize);
        let spent = std::cell::Cell::new(0usize);
        let since_cancel = std::cell::Cell::new(0usize);
        let cancellations = std::cell::Cell::new(0usize);
        let mut cancel = || cancellations.set(cancellations.get() + 1);

        for _ in 0..127 {
            assert!(charge_deferred_reaching_defs(
                &remaining,
                &spent,
                &since_cancel,
                1,
                &mut cancel
            ));
        }
        assert_eq!(cancellations.get(), 0, "below one interval there is no check");
        assert!(charge_deferred_reaching_defs(&remaining, &spent, &since_cancel, 1, &mut cancel));
        assert_eq!(cancellations.get(), 1, "the interval crossing checks cancellation");

        // A large prepayment (index or suffix allocation) also reaches the check.
        assert!(charge_deferred_reaching_defs(&remaining, &spent, &since_cancel, 300, &mut cancel));
        assert_eq!(cancellations.get(), 2, "prepayment cancels immediately, not after the loop");
        assert_eq!(since_cancel.get(), 300 % DEFERRED_REACHING_DEFS_CANCEL_INTERVAL);

        let before_spent = spent.get();
        let before_cancellations = cancellations.get();
        assert!(!charge_deferred_reaching_defs(
            &remaining,
            &spent,
            &since_cancel,
            remaining.get() + 1,
            &mut cancel
        ));
        assert_eq!(spent.get(), before_spent, "a refused payment spends nothing");
        assert_eq!(cancellations.get(), before_cancellations, "a refused payment does no work");
    }

    #[test]
    fn array_add_writeback_proof_yields_to_explicit_byref() {
        let platform = bsl_platform::PlatformData::instance();
        let method = platform.get_method("Array", "Add").unwrap();
        let target = CallValueEffectTarget::Method(method.id);
        let info = crate::method_lookup::to_method_info(&InMemoryDb::new(), method);
        let mut signature = info.candidates.as_slice()[0].clone();

        assert_eq!(signature.params[0].passing, None);
        assert_eq!(
            proven_signature_effect(target, &signature, 1).unwrap().preserved_arguments,
            [0]
        );
        signature.params[0].passing = Some(ParamPassing::ByRef);
        assert!(proven_signature_effect(target, &signature, 1)
            .unwrap()
            .preserved_arguments
            .is_empty());
    }

    #[test]
    fn served_help_covers_only_a_target_it_is_known_not_to_predate() {
        assert!(served_help_covers_target(Some("8.3.27.2214"), None));
        assert!(served_help_covers_target(None, None));
        assert!(served_help_covers_target(Some("8.3.27.2214"), Some("8.3.27")));
        assert!(served_help_covers_target(Some("8.3.27.2214"), Some("8.3.24")));
        assert!(!served_help_covers_target(Some("8.3.27.2214"), Some("8.3.28")));
        assert!(!served_help_covers_target(None, Some("8.3.27")), "unversioned help");
        assert!(!served_help_covers_target(Some("8.3.27.2214"), Some("8.3.x")), "target unparsed");
    }

    #[test]
    fn t12_function_facet_synthesizes_candidate_with_argument_diagnostics() {
        use bsl_types::facet::{ArgArity, FunctionFacet, FunctionOrigin, ParamPassing, ParamSpec};

        let db = InMemoryDb::new();
        let number = db.number(None, None);
        let string = db.string(None, false);
        let facet = FunctionFacet::new(
            Arc::from([ParamSpec::new("value".to_string(), number, ParamPassing::ByVal, false)]),
            Arc::from([None]),
            1,
            ArgArity::Fixed(1),
            number,
            FunctionOrigin::Unknown,
        );

        let candidates = crate::call_resolution::CallCandidateSet::from_function_facet(&facet);
        let resolution = crate::call_resolution::resolve_candidates(&db, &candidates, &[string]);

        assert!(matches!(
            resolution.selection,
            crate::call_resolution::CallSelection::Rejected(
                crate::call_resolution::CallRejection::Type
            )
        ));
        assert_eq!(resolution.return_ty, db.unknown());
        assert_eq!(facet.returns, number);
        assert_eq!(candidates.as_slice()[0].params[0].ty, number);
    }

    #[test]
    fn test_inference_result_default() {
        let result = InferenceResult::default();
        assert_eq!(result.expr_types_by_body.len(), 0);
        assert_eq!(result.diagnostics.len(), 0);
        assert!(!result.has_diagnostics());
    }

    #[test]
    fn a_bare_name_miss_requires_complete_surfaces() {
        assert_eq!(
            classify_bare_name_miss(Vec::new(), bsl_platform::PlatformCatalogStatus::Complete),
            BareNameResolution::Absent
        );
        assert_eq!(
            classify_bare_name_miss(Vec::new(), bsl_platform::PlatformCatalogStatus::Unverified),
            BareNameResolution::Indeterminate {
                gaps: vec![BareNameGap::UnverifiedPlatformCatalog]
            }
        );
        assert_eq!(
            classify_bare_name_miss(
                Vec::new(),
                bsl_platform::PlatformCatalogStatus::UnsupportedTarget,
            ),
            BareNameResolution::Indeterminate {
                gaps: vec![BareNameGap::UnsupportedTargetPlatform]
            }
        );
        assert_eq!(
            classify_bare_name_miss(
                vec![BareNameGap::UnreadUserGlobalSurface],
                bsl_platform::PlatformCatalogStatus::Complete,
            ),
            BareNameResolution::Indeterminate { gaps: vec![BareNameGap::UnreadUserGlobalSurface] }
        );
    }

    /// The gate asks about one surface. `SpreadsheetDocumentDrawingCollection` is
    /// attested for its methods alone (a name read from it is an element name), so a
    /// helper that demanded both would call it a gap for a call as well. No implicit
    /// receiver can be that type, hence the rule is pinned on the helpers the gate is
    /// built from; an end-to-end case needs a form type attested for methods only, which
    /// `platform_overlays.json` does not carry yet.
    #[test]
    fn a_surface_is_judged_on_its_own_attestation() {
        let help =
            bsl_platform::PlatformHelp::without_io(&bsl_platform::PlatformHelpRequest::Bundled)
                .unwrap();
        let data = bsl_platform::PlatformData::from_help(help);
        let methods_only = "SpreadsheetDocumentDrawingCollection";
        assert!(platform_member_surface_is_complete(&data, methods_only, MemberSurface::Methods));
        assert!(!platform_member_surface_is_complete(&data, methods_only, MemberSurface::Fields));
        assert!(platform_types_surface_attested(&data, &[methods_only], MemberSurface::Methods));
        assert!(!platform_types_surface_attested(&data, &[methods_only], MemberSurface::Fields));

        // One unattested or unknown candidate keeps the whole set a gap.
        assert!(!platform_types_surface_attested(
            &data,
            &[methods_only, "NoSuchPlatformType"],
            MemberSurface::Methods
        ));
    }

    #[test]
    fn test_mismatched_arg_count_diagnostic() {
        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        let diag = InferenceDiagnostic::MismatchedArgCount {
            call_expr: expr_id,
            required_count: 2,
            total_count: 2,
            found: 1,
            version_limit: None,
        };

        match diag {
            InferenceDiagnostic::MismatchedArgCount {
                call_expr,
                required_count,
                total_count,
                found,
                ..
            } => {
                assert_eq!(call_expr, expr_id);
                assert_eq!(required_count, 2);
                assert_eq!(total_count, 2);
                assert_eq!(found, 1);
            }
            _ => panic!("Expected MismatchedArgCount"),
        }
    }

    #[test]
    fn test_missing_method_name_diagnostic_filter() {
        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        let make = |method_name: Name, kind: UnresolvedMethodKind| {
            InferenceDiagnostic::UnresolvedMethodCall {
                expr: expr_id,
                receiver_name: Name::new("Запрос"),
                method_name,
                kind,
            }
        };

        for kind in [
            UnresolvedMethodKind::MethodNotFound,
            UnresolvedMethodKind::MethodNotExport,
            UnresolvedMethodKind::SelfMethodNotExport,
        ] {
            assert!(
                is_missing_method_name_diagnostic(&make(Name::missing(), kind)),
                "method-level {kind:?} with Name::missing() must be dropped"
            );
            assert!(
                !is_missing_method_name_diagnostic(&make(Name::new("НетТакогоМетода"), kind)),
                "method-level {kind:?} with a written name must be kept"
            );
        }

        for kind in [
            UnresolvedMethodKind::ReceiverNotResolved,
            UnresolvedMethodKind::ReceiverNameAbsent,
            UnresolvedMethodKind::BodyUnread,
        ] {
            assert!(
                !is_missing_method_name_diagnostic(&make(Name::missing(), kind)),
                "non-method-level {kind:?} must not be dropped when method_name is missing"
            );
        }
    }

    #[test]
    fn test_unresolved_method_call_diagnostic() {
        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        let receiver_name = Name::new("CommonModule");
        let method_name = Name::new("Method");

        let diag = InferenceDiagnostic::UnresolvedMethodCall {
            expr: expr_id,
            receiver_name: receiver_name.clone(),
            method_name: method_name.clone(),
            kind: UnresolvedMethodKind::MethodNotFound,
        };

        match diag {
            InferenceDiagnostic::UnresolvedMethodCall {
                expr,
                receiver_name: r,
                method_name: m,
                kind,
            } => {
                assert_eq!(expr, expr_id);
                assert_eq!(r, receiver_name);
                assert_eq!(m, method_name);
                assert_eq!(kind, UnresolvedMethodKind::MethodNotFound);
            }
            _ => panic!("Expected UnresolvedMethodCall"),
        }
    }

    #[test]
    fn test_type_mismatch_diagnostic() {
        let db = InMemoryDb::new();
        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        let expected_ty = db.number(None, None);
        let actual_ty = db.string(None, false);

        let diag = InferenceDiagnostic::TypeMismatch {
            expr: expr_id,
            expected: expected_ty,
            actual: actual_ty,
            from_doc_comment: false,
        };

        match diag {
            InferenceDiagnostic::TypeMismatch { expr, expected, actual, .. } => {
                assert_eq!(expr, expr_id);
                assert_eq!(expected, expected_ty);
                assert_eq!(actual, actual_ty);
            }
            _ => panic!("Expected TypeMismatch"),
        }
    }

    #[test]
    fn test_unresolved_field_diagnostic() {
        let db = InMemoryDb::new();
        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        let receiver_ty = db.metadata_ref(
            hir_def::ty::MetadataKind::CatalogRef,
            "Номенклатура".to_string(),
            &RootConfigCtx,
        );
        let field_name = Name::new("НесуществующееПоле");

        let diag = InferenceDiagnostic::UnresolvedField {
            expr: expr_id,
            receiver_ty,
            field_name: field_name.clone(),
        };

        match diag {
            InferenceDiagnostic::UnresolvedField { expr, receiver_ty: r, field_name: f } => {
                assert_eq!(expr, expr_id);
                assert_eq!(r, receiver_ty);
                assert_eq!(f, field_name);
            }
            _ => panic!("Expected UnresolvedField"),
        }
    }

    #[test]
    fn test_inference_result_with_diagnostics() {
        let mut result = InferenceResult::default();
        assert!(!result.has_diagnostics());

        let expr_id = ExprId::from_raw(la_arena::RawIdx::from_u32(0));
        result.diagnostics.push((
            DefWithBodyId::ModuleCode,
            InferenceDiagnostic::MismatchedArgCount {
                call_expr: expr_id,
                required_count: 2,
                total_count: 2,
                found: 1,
                version_limit: None,
            },
        ));

        assert!(result.has_diagnostics());
        assert_eq!(result.diagnostics.len(), 1);
    }

    fn first_sig(
        db: &dyn bsl_types::intern::TypeKernelDb,
        builtins: &builtin::BuiltinFunctions,
        name: &str,
    ) -> hir_def::ty::FunctionSignature {
        let sigs = builtins.get(name).unwrap_or_else(|| panic!("{name} should exist"));
        sigs[0].lower(db)
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_builtin_function_lookup() {
        let db = bsl_types::testing::InMemoryDb::new();
        let builtins = builtin::builtin_functions();

        let strlen_sig = first_sig(&db, builtins, "стрдлина");
        assert_eq!(strlen_sig.ret, db.number(None, None));
        assert_eq!(strlen_sig.params.len(), 1);
        assert_eq!(strlen_sig.params[0], db.string(None, false));

        let strlen_en = first_sig(&db, builtins, "strlen");
        assert_eq!(strlen_en.ret, db.number(None, None));

        let upper_case = builtins.get("СТРДЛИНА");
        assert!(upper_case.is_some(), "Lookup should be case-insensitive");
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_builtin_date_function() {
        let db = bsl_types::testing::InMemoryDb::new();
        let builtins = builtin::builtin_functions();

        let current_date = first_sig(&db, builtins, "текущаядата");
        assert_eq!(current_date.ret, db.date(bsl_types::facet::DateComponent::DateTime));
        assert!(current_date.params.is_empty());

        let year = first_sig(&db, builtins, "год");
        assert_eq!(year.ret, db.number(None, None));
        assert_eq!(year.params.len(), 1);
        assert_eq!(year.params[0], db.date(bsl_types::facet::DateComponent::DateTime));
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_builtin_type_function() {
        let db = bsl_types::testing::InMemoryDb::new();
        let builtins = builtin::builtin_functions();

        let type_of = first_sig(&db, builtins, "типзнч");
        assert_eq!(type_of.ret, db.type_descriptor());
    }

    fn make_expr(idx: u32) -> ExprId {
        ExprId::from_raw(la_arena::RawIdx::from_u32(idx))
    }

    #[test]
    fn body_inference_result_empty_for_preserves_owner() {
        let method_owner = DefWithBodyId::Method(hir_def::MethodKey::first("М7"));
        let method_empty = BodyInferenceResult::empty_for(method_owner);
        assert_eq!(method_empty.owner, method_owner);
        assert!(method_empty.var_types.is_empty());
        assert!(method_empty.implicit_locals.is_empty());
        assert!(method_empty.binding_types.is_empty());
        assert!(method_empty.expr_types.is_empty());
        assert!(method_empty.diagnostics.is_empty());
        assert!(method_empty.call_arg_bindings.is_empty());
        assert!(method_empty.return_expr_ids.is_empty());

        let module_empty = BodyInferenceResult::empty_for(DefWithBodyId::ModuleCode);
        assert_eq!(module_empty.owner, DefWithBodyId::ModuleCode);
    }

    #[test]
    fn module_code_inference_result_default_is_module_owner() {
        let result = ModuleCodeInferenceResult::default();
        assert_eq!(result.owner, DefWithBodyId::ModuleCode);
        assert!(result.var_types.is_empty());
        assert!(result.expr_types.is_empty());
    }

    #[test]
    fn module_code_inference_result_from_body_preserves_fields() {
        let db = InMemoryDb::new();
        let mut body = BodyInferenceResult::empty_for(DefWithBodyId::ModuleCode);
        body.var_types.insert("х".to_string(), db.string(None, false));
        body.expr_types.insert(make_expr(3), db.boolean());
        body.diagnostics.push(InferenceDiagnostic::TypeMismatch {
            expr: make_expr(4),
            expected: db.string(None, false),
            actual: db.number(None, None),
            from_doc_comment: false,
        });

        let lifted = ModuleCodeInferenceResult::from_body(body);

        assert_eq!(lifted.owner, DefWithBodyId::ModuleCode);
        assert_eq!(lifted.var_types.get("х").copied(), Some(db.string(None, false)),);
        assert_eq!(lifted.expr_types.get(&make_expr(3)).copied(), Some(db.boolean()),);
        assert_eq!(lifted.diagnostics.len(), 1);
    }

    #[test]
    fn infer_owner_result_method_accessors_route_to_method_payload() {
        let db = InMemoryDb::new();
        let mut body =
            BodyInferenceResult::empty_for(DefWithBodyId::Method(hir_def::MethodKey::first("М2")));
        body.var_types.insert("х".to_string(), db.number(None, None));
        body.expr_types.insert(make_expr(5), db.string(None, false));

        let routed = InferOwnerResult::Method(Arc::new(body));

        assert_eq!(routed.owner(), DefWithBodyId::Method(hir_def::MethodKey::first("М2")));
        assert_eq!(routed.type_id_of_expr(make_expr(5)), Some(db.string(None, false)));
        assert_eq!(routed.type_id_of_expr(make_expr(99)), None);
        assert_eq!(routed.var_types().get("х").copied(), Some(db.number(None, None)),);
        assert!(routed.implicit_locals().is_empty());
        assert!(routed.binding_types().is_empty());
    }

    #[test]
    fn infer_owner_result_module_code_accessors_route_to_module_payload() {
        let db = InMemoryDb::new();
        let mut mc = ModuleCodeInferenceResult::default();
        mc.var_types.insert("у".to_string(), db.boolean());
        mc.expr_types.insert(make_expr(1), db.date(DateComponent::DateTime));

        let routed = InferOwnerResult::ModuleCode(Arc::new(mc));

        assert_eq!(routed.owner(), DefWithBodyId::ModuleCode);
        assert_eq!(routed.type_id_of_expr(make_expr(1)), Some(db.date(DateComponent::DateTime)));
        assert_eq!(routed.var_types().get("у").copied(), Some(db.boolean()),);
    }

    #[test]
    fn templated_object_kinds_are_not_closed_standalone_platform_objects() {
        let help =
            bsl_platform::PlatformHelp::without_io(&bsl_platform::PlatformHelpRequest::Bundled)
                .unwrap();
        let platform = bsl_platform::PlatformData::from_help(help);

        // Control: a concrete attested platform type stays closed.
        assert!(platform_object_surface_is_closed(
            &platform,
            "ОбластьЯчеекТабличногоДокумента",
            MemberSurface::Fields,
        ));

        // Bare kind names and placeholder-suffixed families are attested for
        // implicit-receiver checks, but a standalone `PlatformObject` of such a
        // kind carries no configuration metadata and must stay open.
        for name in [
            "СправочникОбъект",
            "CatalogObject",
            "ДокументОбъект",
            "DocumentObject",
            "СправочникОбъект.&lt;Имя справочника&gt;",
            "CatalogObject.&lt;Catalog name&gt;",
        ] {
            assert!(
                platform.platform_type_member_surface_verified(name, MemberSurface::Fields),
                "precondition: {name} must carry the fields attestation"
            );
            assert!(
                !platform_object_surface_is_closed(&platform, name, MemberSurface::Fields),
                "standalone PlatformObject({name}) must not be treated as a closed field receiver"
            );
        }
    }

    #[test]
    fn ordinary_form_and_extensions_are_not_closed_standalone_platform_objects() {
        let help =
            bsl_platform::PlatformHelp::without_io(&bsl_platform::PlatformHelpRequest::Bundled)
                .unwrap();
        let platform = bsl_platform::PlatformData::from_help(help);

        // Control: concrete attested types (including an unextended form control)
        // stay closed for methods.
        for control in ["ЗаписьJSON", "Массив", "КнопкаФормы"] {
            assert!(
                platform_object_surface_is_closed(&platform, control, MemberSurface::Methods),
                "control {control} must remain a closed method receiver"
            );
        }

        // `Форма` and its extension types carry `["methods"]` attestations for
        // composite checks, but a standalone `PlatformObject` of any of them
        // lacks mixed-in extensions and form module exports and must stay open.
        for name in [
            "Форма",
            "Расширение формы элемента справочника",
            "Catalog item form extension",
            "Расширение формы списка справочника",
            "Catalog list form extension",
            "ФормаКлиентскогоПриложения",
            "ClientApplicationForm",
            "Расширение формы клиентского приложения для документа",
            "Client application form extension for documents",
            "ОтчетОбъект",
            "ReportObject",
            "ВнешняяОбработка",
            "ExternalDataProcessor",
            "ВнешнийОтчет",
            "ExternalReport",
            "ДокументМенеджер",
            "DocumentManager",
            "РегистрСведенийНаборЗаписей",
            "КонстантаМенеджерЗначения",
        ] {
            assert!(
                platform.platform_type_member_surface_verified(name, MemberSurface::Methods),
                "precondition: {name} must carry the methods attestation"
            );
            assert!(
                !platform_object_surface_is_closed(&platform, name, MemberSurface::Methods),
                "standalone PlatformObject({name}) must not be treated as a closed method receiver"
            );
        }

        // An ordinary form's table box gains properties and methods from the
        // per-owner table box extension types (`Catalog list table box extension`,
        // `Accounting register recordset table box extension`), so it stays open
        // for both surfaces even though its own method surface is attested.
        for surface in [MemberSurface::Methods, MemberSurface::Fields] {
            assert!(
                !platform_object_surface_is_closed(&platform, "ТабличноеПоле", surface),
                "standalone PlatformObject(ТабличноеПоле) must not be closed for {surface:?}"
            );
        }
    }

    fn synthetic_type_rejected_binding(
        db: &InMemoryDb,
        sigs: Vec<(
            crate::call_resolution::CallSignature,
            crate::call_resolution::CandidateDisposition,
        )>,
    ) -> CallArgBinding {
        use crate::call_resolution::{
            ArityUsage, CallCandidateSet, CallRejection, CallResolution, CallSelection,
            CandidateApplicability, CandidateEvaluation, CandidateFact,
        };

        let mut signatures = Vec::with_capacity(sigs.len());
        let mut facts = Vec::with_capacity(sigs.len());
        for (sig, disposition) in sigs {
            let id = sig.id;
            let return_ty = sig.return_ty;
            signatures.push(sig);
            facts.push(CandidateFact {
                id,
                return_ty,
                evaluation: CandidateEvaluation::ArityCompatible {
                    usage: ArityUsage { actual: 3, defaults_used: 0, variadic_arguments: 0 },
                    applicability: CandidateApplicability::Incompatible { arguments: Box::new([]) },
                },
                score: None,
                disposition,
            });
        }
        let set = CallCandidateSet::merge_by_id(db, signatures).expect("unique candidate ids");
        CallArgBinding {
            owner: DefWithBodyId::ModuleCode,
            call_expr: make_expr(0),
            args: vec![make_expr(1), make_expr(2), make_expr(3)],
            candidate: CandidateCallBinding {
                candidates: set,
                resolution: CallResolution {
                    candidates: facts.into_boxed_slice(),
                    selection: CallSelection::Rejected(CallRejection::Type),
                    return_ty: db.unknown(),
                },
            },
            in_dead_branch: false,
            min_platform: None,
        }
    }

    fn platform_global_sig(
        db: &InMemoryDb,
        ordinal: usize,
        params: Vec<(crate::call_resolution::CallParamMode, Option<ParamPassing>)>,
    ) -> crate::call_resolution::CallSignature {
        use crate::call_resolution::{
            BuiltinCallableId, CallParam, CallSignature, CandidateId, CandidateOrigin,
            CandidateProvenance,
        };

        let built: Vec<CallParam> = params
            .into_iter()
            .enumerate()
            .map(|(idx, (mode, passing))| CallParam {
                name: format!("П{idx}").into(),
                ty: db.string(None, false),
                has_default: false,
                mode,
                passing,
                result_follows_argument_text: false,
                min_version: None,
            })
            .collect();
        let max_args =
            if built.iter().any(|p| p.mode == crate::call_resolution::CallParamMode::Variadic) {
                None
            } else {
                Some(built.len())
            };
        CallSignature {
            id: CandidateId::Builtin {
                callable: BuiltinCallableId::PlatformGlobal(1),
                signature_ordinal: ordinal,
            },
            required_args: built.len(),
            max_args,
            params: built.into_boxed_slice(),
            return_ty: db.string(None, false),
            origin: CandidateOrigin::Builtin,
            environment: hir_def::execution_env::EnvFlags::ALL,
            provenance: CandidateProvenance::Builtin(BuiltinCallableId::PlatformGlobal(1)),
            from_doc_comment: false,
        }
    }

    #[test]
    fn argument_passing_consensus_on_type_rejected_candidates() {
        use crate::call_resolution::{
            ArityMismatch, CallParamMode, CandidateDisposition, CandidateRejection,
        };

        let db = InMemoryDb::new();
        let type_rej = || {
            CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible {
                arguments: Box::new([]),
            })
        };
        let arity_rej = || {
            CandidateDisposition::Rejected(CandidateRejection::Arity(ArityMismatch::TooMany {
                actual: 3,
                maximum: 1,
            }))
        };

        // Two agreeing ByVal candidates -> Some(ByVal), while sole_candidate() stays None.
        let both_val = synthetic_type_rejected_binding(
            &db,
            vec![
                (
                    platform_global_sig(
                        &db,
                        0,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByVal))],
                    ),
                    type_rej(),
                ),
                (
                    platform_global_sig(
                        &db,
                        1,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByVal))],
                    ),
                    type_rej(),
                ),
            ],
        );
        assert_eq!(both_val.candidate.resolution.selection.sole_candidate(), None);
        assert_eq!(
            argument_passing_in_binding(&both_val, 0, |_, _| None),
            Some(ParamPassing::ByVal)
        );

        // Disagreement [ByVal, ByRef] -> None (conservative Unattested).
        let mixed = synthetic_type_rejected_binding(
            &db,
            vec![
                (
                    platform_global_sig(
                        &db,
                        0,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByVal))],
                    ),
                    type_rej(),
                ),
                (
                    platform_global_sig(
                        &db,
                        1,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByRef))],
                    ),
                    type_rej(),
                ),
            ],
        );
        assert_eq!(argument_passing_in_binding(&mixed, 0, |_, _| None), None);

        // One unattested [ByVal, None] -> None.
        let unattested = synthetic_type_rejected_binding(
            &db,
            vec![
                (
                    platform_global_sig(
                        &db,
                        0,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByVal))],
                    ),
                    type_rej(),
                ),
                (platform_global_sig(&db, 1, vec![(CallParamMode::Positional, None)]), type_rej()),
            ],
        );
        assert_eq!(argument_passing_in_binding(&unattested, 0, |_, _| None), None);

        // Arity-rejected ByRef candidate is ignored when the only TypeIncompatible candidate is ByVal.
        let with_arity = synthetic_type_rejected_binding(
            &db,
            vec![
                (
                    platform_global_sig(
                        &db,
                        0,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByVal))],
                    ),
                    type_rej(),
                ),
                (
                    platform_global_sig(
                        &db,
                        1,
                        vec![(CallParamMode::Positional, Some(ParamPassing::ByRef))],
                    ),
                    arity_rej(),
                ),
            ],
        );
        assert_eq!(
            argument_passing_in_binding(&with_arity, 0, |_, _| None),
            Some(ParamPassing::ByVal)
        );
    }

    #[test]
    fn argument_passing_variadic_tail_on_type_rejected_candidate() {
        use crate::call_resolution::{CallParamMode, CandidateDisposition, CandidateRejection};

        let db = InMemoryDb::new();
        let type_rej = CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible {
            arguments: Box::new([]),
        });
        let variadic = synthetic_type_rejected_binding(
            &db,
            vec![(
                platform_global_sig(
                    &db,
                    0,
                    vec![
                        (CallParamMode::Positional, Some(ParamPassing::ByVal)),
                        (CallParamMode::Variadic, Some(ParamPassing::ByVal)),
                    ],
                ),
                type_rej.clone(),
            )],
        );
        // Position 2 falls beyond the 2 declared params onto the variadic tail.
        assert_eq!(
            argument_passing_in_binding(&variadic, 2, |_, _| None),
            Some(ParamPassing::ByVal)
        );

        let fixed = synthetic_type_rejected_binding(
            &db,
            vec![(
                platform_global_sig(
                    &db,
                    0,
                    vec![
                        (CallParamMode::Positional, Some(ParamPassing::ByVal)),
                        (CallParamMode::Positional, Some(ParamPassing::ByVal)),
                    ],
                ),
                type_rej,
            )],
        );
        assert_eq!(argument_passing_in_binding(&fixed, 2, |_, _| None), None);
    }

    #[test]
    fn malformed_variadic_tail_does_not_infer_by_val() {
        use crate::call_resolution::{
            resolve_candidates, CallParamMode, CandidateDisposition, CandidateRejection,
        };

        let db = InMemoryDb::new();
        let sig = platform_global_sig(
            &db,
            0,
            vec![
                (CallParamMode::Variadic, Some(ParamPassing::ByVal)),
                (CallParamMode::Positional, Some(ParamPassing::ByRef)),
            ],
        );
        let mut binding = synthetic_type_rejected_binding(
            &db,
            vec![(
                sig,
                CandidateDisposition::Rejected(CandidateRejection::TypeIncompatible {
                    arguments: Box::new([]),
                }),
            )],
        );
        binding.candidate.resolution = resolve_candidates(
            &db,
            &binding.candidate.candidates,
            &[db.string(None, false), db.string(None, false), db.string(None, false)],
        );
        assert_eq!(argument_passing_in_binding(&binding, 2, |_, _| None), None);
        assert_eq!(argument_passing_in_binding(&binding, 0, |_, _| None), None);
    }
}
