use base_db::FileIdInput;
use bsl_platform::deprecation::{self, ElementKind, Lookup};
use bsl_platform::{CallValueEffect, CallValueEffectTarget, MemberSurface, ParamPassing};
use bsl_types::builders::{Builders, FixedConfigCtx};
use bsl_types::facet::{DateComponent, FormDataFacet, MdoRefFacet, ProjectionSource};
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{ConfigId, Projection, TypeId, TypeKind};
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
pub use branch_flow::FormDataMetadataCall;
#[path = "infer_form_self.rs"]
mod form_self_members;
use form_self_members::{
    effective_body_env, routed_inference_context, weaving_body_env, RoutedEnv,
};
pub use form_self_members::{routed_owner_compilation_modes, weaving_owner_has_form_context};
#[path = "infer_guarded_calls.rs"]
mod guarded_calls;
use guarded_calls::{guarded_global_call, guarded_module_call};
#[path = "infer_indexability.rs"]
mod indexability;
pub use indexability::unshadowed_platform_global_calls_for_policy;
pub(crate) use indexability::{
    builtin_first_arg_callees, closed_platform_type_candidate, eval_binary_op_type,
    eval_narrow_rhs, eval_unary_op_type, is_proven_non_indexable, value_may_hold_open_result,
    value_may_hold_open_result_with_index,
};
#[path = "infer_module_variables.rs"]
mod module_variables;
pub(crate) use module_variables::OpenArgSuppressions;
use module_variables::OpenWalk;
#[path = "infer_query_facts.rs"]
mod query_facts;
#[path = "infer_register_records.rs"]
mod register_records;
#[path = "infer_replacement.rs"]
mod replacement;
#[path = "infer_search_by_literal.rs"]
mod search_by_literal;
#[path = "infer_style_constructors.rs"]
mod style_constructors;
pub use replacement::{replacement_applicability, ReplacementApplicability};

mod bare_names;
mod body_driver;
mod call_effects;
mod call_passing;
mod calls;
mod compile_scopes;
mod context_init;
mod diagnostics;
mod env_compat;
mod exprs;
mod implicit_receiver_calls;
mod openness;
mod path_prover;
mod qualified_calls;
mod reaching_flow;
mod results;
mod routed_queries;
mod stmts;
mod surface_and_exports;
mod text_flow;

use call_passing::*;
pub(crate) use call_passing::{
    argument_passing_in_binding_for_db, argument_passing_of, assignment_target_base,
    declared_argument_passing_of, selected_signature,
};
pub use call_passing::{is_self_name, platform_call_effects};

use compile_scopes::*;
pub(crate) use compile_scopes::{
    active_local_bindings_for_preproc, classify_self_write_target, module_variable_names,
    type_may_be_module_self, SelfWriteTarget, SharedModuleVars,
};

pub use diagnostics::{
    ArgCountVersionLimit, CallArgBinding, CandidateCallBinding, EnvCalleeKind, EnvMemberKind,
    ImplicitDatabaseReadKind, InferenceDiagnostic, RefPresentationCause, UninitializedPath,
    UnresolvedMethodKind,
};

pub(crate) use results::heap_estimate;
use results::BareNameVerdict;
pub use results::{
    BareNameGap, BareNameOrigin, BareNameResolution, BareNameUse, BodyInferenceResult,
    EffectiveReturn, ImplicitLocalAssignment, ImplicitLocalInfo, InferOwnerResult, InferenceResult,
    ModuleCodeInferenceResult,
};

use routed_queries::*;
pub use routed_queries::{
    effective_changed_methods, effective_method_returns, infer_effective, infer_effective_owner,
    infer_module_code_query, infer_owner, infer_query, infer_weaving, infer_weaving_owner,
    owner_compilation_modes, owner_possible_env_modes, type_of_expr_query,
    unshadowed_platform_global_calls,
};
pub(crate) use routed_queries::{
    infer_effective_owner_for_notify, infer_owner_for_notify, infer_weaving_owner_for_notify,
    set_infer_lru_capacities, shadowed_call_names, weaving_proceed_facts, WeavingProceedFacts,
};

pub(crate) use surface_and_exports::platform_object_surface_is_closed;
use surface_and_exports::*;

use text_flow::*;
pub(crate) use text_flow::{
    is_non_val_param, unscoped_local_names, NotifyConstructorEnvironment, TextCompilation, TextFlow,
};

/// One definition reaching a use: the statement that made it, and the type
/// inference recorded for the value it puts in the variable.
///
/// `stmt` is `None` for a definition that is not a statement at all — a
/// parameter, a bare `Перем`, a loop binding, a possible write. `ty` is `None`
/// when inference recorded no type for it, which is the ordinary answer for a
/// BSL parameter: the language declares none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ReachingDef {
    stmt: Option<StmtId>,
    binding: Option<BindingId>,
    ty: Option<TypeId>,
    /// A call taking the name bare or a `Выполнить` may have rebound it to a
    /// value this body does not show, or may have left it as it was.
    possible_write: bool,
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
    resolved: FxHashMap<(ExprId, bool), Option<Vec<TypeId>>>,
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
    /// True when the top-level local read itself had no executable reaching-definition state
    /// (for example in unreachable code), as opposed to reaching an untyped or opaque path.
    no_flow_state: bool,
    /// Follow in-place index writes (`Об[k] = v`) back to the definitions that bound `Об`.
    /// Valid for the receiver's own identity/methods, cleared whenever stepping into a member
    /// or element whose value an index write can replace.
    follow_in_place_writes: bool,
    reject_by_ref_params: bool,
    reject_open_calls: bool,
    /// Refuse user method/function calls whose sequential return type is not flow-proved.
    reject_user_calls: bool,
    /// Refuse user method/function calls whose return type is not fixed by documentation.
    reject_undocumented_user_calls: bool,
    /// Resolve `Движения.<Регистр>` on a proven document collection to its record-set type.
    resolve_register_records_members: bool,
    stmt_reads: Option<Arc<dataflow::reaching_defs::StatementReadIndex>>,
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
    /// A parameter or `Для` counter whose type is already recorded on the binding.
    Binding(TypeId),
    /// A parameter, a declaration, a `Для` counter or anything else whose value is not an
    /// expression of this body.
    Opaque,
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
    /// Set while a body is read for the summary of module variables: it reads none itself, and
    /// keeps a local as plain as the receivers the path walk compares it with.
    module_variables_suspended: bool,
    /// Set once this body reads a module variable whose module has syntax-error lost writes.
    saw_lost_write_module_var: Cell<bool>,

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

    /// Unshadowed one-argument platform `Тип("...")` / `Type("...")` calls, recorded at each
    /// expression's own compilation mode.
    platform_type_ctor_calls: FxHashSet<ExprId>,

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
    /// Lazily built batch statement-read index for the body's executable reaching definitions,
    /// avoiding repeated block prefix replays when expanding in-place index writes.
    executable_stmt_reads: std::cell::OnceCell<Arc<dataflow::reaching_defs::StatementReadIndex>>,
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
    possible_env_known: bool,
    /// Environments compatible with `Сервер = true` / `Сервер = false` at the current statement.
    possible_server_true: hir_def::execution_env::EnvFlags,
    possible_server_false: hir_def::execution_env::EnvFlags,
    possible_mobile: u8,
    initial_server_mode: Option<bool>,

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
            &FixedConfigCtx::ROOT,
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

    #[test]
    fn platform_type_ctor_calls_are_counted_in_heap_estimates() {
        let mut r = ModuleCodeInferenceResult::default();
        let before = heap_estimate::module_code_inference_result_heap(&Arc::new(
            ModuleCodeInferenceResult::default(),
        ));
        for i in 0..256u32 {
            r.platform_type_ctor_calls.insert(ExprId::from_raw(i.into()));
        }
        let after = heap_estimate::module_code_inference_result_heap(&Arc::new(r));
        assert!(after > before);
    }
}
