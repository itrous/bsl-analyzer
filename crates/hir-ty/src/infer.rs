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
pub use form_self_members::routed_owner_compilation_modes;
use form_self_members::{
    effective_body_env, routed_inference_context, weaving_body_env, RoutedEnv,
};
#[path = "infer_guarded_calls.rs"]
mod guarded_calls;
use guarded_calls::{guarded_global_call, guarded_module_call};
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
mod call_effects;
mod call_passing;
mod calls;
mod compile_scopes;
mod diagnostics;
mod env_compat;
mod implicit_receiver_calls;
mod openness;
mod path_prover;
mod qualified_calls;
mod reaching_flow;
mod results;
mod routed_queries;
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
    /// rather than an object. Bare-call absence stays silent (as for `Unreadable`),
    /// while bare reads and guard-call shadowing consult the form/list/register surface
    /// (including a register's `RecordSetModule` when present).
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
    UNDOCUMENTED_PLATFORM_GLOBALS.iter().any(|global| stdx::case::eq_ignore_case(global, name))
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

#[derive(Debug, Clone, Copy)]
struct GlobalCallableVariant {
    method: hir_def::MethodId,
    host: hir_def::resolver::GlobalExportHost,
}

#[derive(Debug, Clone)]
struct GlobalCallableExport {
    variants: Vec<GlobalCallableVariant>,
    /// Every distinct module exporting this name (global common + application), for shadowing checks.
    all_modules: Vec<hir_def::ModuleId>,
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
    executable_stmt_reads: std::cell::OnceCell<dataflow::reaching_defs::StatementReadIndex>,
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

impl<'db> InferenceContext<'db> {
    /// Inference over a body the database does not memoise under `owner`, such
    /// as a synthetic one: its flow is built from the body itself.
    pub fn new(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        owner: DefWithBodyId,
        body: &Arc<Body>,
    ) -> Self {
        Self::new_impl(db, file_id, None, owner, Self::own_flow(owner, body), true)
    }

    fn own_flow(owner: DefWithBodyId, body: &Arc<Body>) -> BodyFlow {
        BodyFlow::detached(Arc::clone(body), matches!(owner, DefWithBodyId::Method(_)))
    }

    fn new_impl(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        local_symbols: Option<Arc<ModuleInterface>>,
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
        let keep_possible_env = with_body_env
            || db.module_metadata(hir_def::ModuleId::new(file_id)).module_type
                == bsl_metadata::ModuleType::CommonModule;
        let (possible_env, initial_modes) = if !keep_possible_env {
            let (st, sf) = hir_def::execution_env::initial_server_mode_envs(
                hir_def::execution_env::EnvFlags::ALL,
            );
            let mobile =
                Self::owner_compilation_modes_for(db, file_id, local_symbols.as_deref(), owner)
                    .1
                    .mobile;
            (None, hir_def::execution_env::CompilationModes { desktop: [sf, st], mobile })
        } else {
            Self::owner_compilation_modes_for(db, file_id, local_symbols.as_deref(), owner)
        };
        let initial_st = initial_modes.desktop[1];
        let initial_sf = initial_modes.desktop[0];
        let initial_mobile = initial_modes.mobile;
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
        let initial_dead_branch =
            possible_env.is_some_and(|possible| possible.is_empty()) && initial_mobile == 0;
        let initial_dead_mode = initial_dead_branch
            || (with_body_env
                && initial_st.is_empty()
                && initial_sf.is_empty()
                && initial_mobile == 0);
        let mut scopes = BodyCompileScopes::default();
        collect_body_compile_scopes(
            body,
            body.body_stmts_typed(),
            PreprocBranchState {
                definite: body_env,
                possible: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
                possible_known: possible_env.is_some(),
                server_true: initial_st,
                server_false: initial_sf,
                definite_mobile: initial_mobile,
                mobile: initial_mobile,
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
            local_symbols,
            effective_extension: None,
            local_effective_returns: None,
            weaving_base: None,
            proceed_return: None,
            proceed_arity: None,
            owner,
            body: Arc::clone(body),
            flow,
            query_facts_deferred: false,
            module_variables_suspended: false,
            saw_lost_write_module_var: Cell::new(false),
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
            executable_stmt_reads: std::cell::OnceCell::new(),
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
            platform_type_ctor_calls: FxHashSet::default(),
            body_env,
            checked_env: opts.checked_environments,
            in_uncompiled_branch: false,
            possible_env: possible_env.unwrap_or(hir_def::execution_env::EnvFlags::EMPTY),
            possible_env_known: possible_env.is_some(),
            possible_server_true: initial_st,
            possible_server_false: initial_sf,
            possible_mobile: initial_mobile,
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
        Self::new_impl(
            db,
            mid.module.file_id,
            None,
            DefWithBodyId::Method(mid.local_id),
            flow,
            true,
        )
    }

    /// Inference over the module-level code of `file_id`; when `body` is its
    /// memoised body, its flow reads the module-code memos.
    pub fn new_for_module_code(
        db: &'db dyn HirDatabase,
        file_id: FileId,
        body: &Arc<Body>,
    ) -> Self {
        let flow = BodyFlow::for_module_code(db, file_id, body);
        Self::new_impl(db, file_id, None, DefWithBodyId::ModuleCode, flow, true)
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
        let context_file_id = ext_file_id.unwrap_or(base_file_id);
        let mut ctx = Self::new_impl(
            db,
            context_file_id,
            Some(local_symbols),
            owner,
            Self::own_flow(owner, body),
            false,
        );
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
        // Form/object weaving and common-module interceptors (`&Перед`/`&После`/`&Вместо`)
        // inherit their effective environment from the intercepted base method; non-interceptor
        // procedures in an adopted common module keep the module's own flags and `#Если` regions.
        let with_body_env = Self::weaving_keeps_body_env(db, ext_file_id, owner);
        let mut ctx = Self::new_impl(
            db,
            ext_file_id,
            None,
            owner,
            Self::own_flow(owner, body),
            with_body_env,
        );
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
                            slot.insert(GlobalCallableExport {
                                variants: vec![variant],
                                all_modules: vec![method.module],
                            });
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            let export = slot.get_mut();
                            if !export.all_modules.contains(&method.module) {
                                export.all_modules.push(method.module);
                            }
                            if export.variants.iter().all(|v| {
                                matches!(
                                    v.host,
                                    hir_def::resolver::GlobalExportHost::ApplicationModule(_)
                                )
                            }) && matches!(
                                entry.host,
                                hir_def::resolver::GlobalExportHost::ApplicationModule(_)
                            ) {
                                export.variants.push(variant);
                            }
                        }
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
        for (key, module) in
            common.extra_callable_modules.into_iter().chain(application.extra_callable_modules)
        {
            if let Some(export) = callables.get_mut(&key) {
                if !export.all_modules.contains(&module) {
                    export.all_modules.push(module);
                }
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
            InferenceDiagnostic::LockForUpdateWithoutTotalsSplitting { lhs, .. } => *lhs,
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
            InferenceDiagnostic::SearchByLiteral { expr, .. } => *expr,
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

    fn text_environments(&self) -> Option<ModeMasks> {
        if let Some(env) = self.routed_env {
            return env.configured;
        }
        if !self.possible_env_known {
            let (all_st, all_sf) = hir_def::execution_env::initial_server_mode_envs(
                hir_def::execution_env::EnvFlags::ALL,
            );
            let unconstrained = self.possible_server_true == all_st
                && self.possible_server_false == all_sf
                && self.possible_mobile == hir_def::execution_env::MOBILE_ALL;
            return (!unconstrained)
                .then_some([self.possible_server_false, self.possible_server_true]);
        }
        let env = self.possible_env;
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
        let form_data_metadata_calls = self.finish_form_data_metadata_calls();
        let shadow_facts = crate::static_string::CallShadowFacts::collect(
            &self.user_call_targets,
            &self.bare_name_resolutions,
        );
        let query_facts_incomplete = self.query_facts_deferred;
        let query_facts =
            if query_facts_incomplete { Default::default() } else { self.query_facts() };
        let (local_writes, visible_export_writes) = self.local_writes();
        let spreadsheet_style_constructors = if query_facts_incomplete {
            Box::default()
        } else {
            self.spreadsheet_style_constructors(&local_writes)
        };
        let open_result = self.returns_open_value();
        let open_arg_suppressions = if query_facts_incomplete {
            OpenArgSuppressions::default()
        } else {
            self.collect_open_arg_suppressions()
        };
        let reaching_defs_incomplete = self.reaching_defs_skipped.get();
        let reaching_defs_work_spent = self.reaching_defs_work_spent.get();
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
                visible_export_writes,
                environments: self.text_environments(),
                mobile: self.routed_env.map_or(self.possible_mobile, |env| env.mobile),
                context_file: Some(self.context_file_id),
                paired_base: self.paired_base(),
                proceed_base: self.proceed_base,
                torn_exports: self.torn_exports.into_boxed_slice(),
                shadow_facts,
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
            form_data_metadata_calls,
            spreadsheet_style_constructors,
            open_result,
            open_arg_suppressions,
            platform_type_ctor_calls: self.platform_type_ctor_calls,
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
            self.check_lock_for_update_without_totals_splitting();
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
                        let resolver = self.get_resolver();
                        let obj_resolver = crate::object_resolver::DbObjectResolver::new(
                            self.db,
                            self.context_file_id,
                        );
                        let form_attribute =
                            self.form_self_receiver_name(ExprId::from_idx(*base)).and_then(|_| {
                                crate::form_attr::resolve_form_attribute(self.db, &resolver, field)
                            });
                        if let Some(ty) = form_attribute {
                            self.expr_types.insert(target_id, ty);
                            infer_target = false;
                        } else if let Some(info) =
                            self.form_member_field(ExprId::from_idx(*base), base_ty, field)
                        {
                            if let crate::field_enum::FieldOrigin::PlatformProperty { env } =
                                info.origin
                            {
                                self.check_member_env(
                                    target_id,
                                    field,
                                    env,
                                    EnvMemberKind::Property,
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
                            if info.is_readonly
                                && (!self.needs_readonly_path_proof(base_ty)
                                    || self.readonly_field_holds_on_every_write(
                                        ExprId::from_idx(*base),
                                        base_ty,
                                        field,
                                    ))
                            {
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
                let parent_mobile = self.possible_mobile;
                let parent_uncompiled = self.in_uncompiled_branch;
                let parent_dead = self.in_dead_branch;
                let parent_dead_mode = self.in_dead_mode;
                let mut cursor = PreprocBranchCursor::from_state(PreprocBranchState {
                    definite: parent,
                    possible: parent_possible,
                    possible_known: self.possible_env_known,
                    server_true: parent_st,
                    server_false: parent_sf,
                    definite_mobile: parent_mobile,
                    mobile: parent_mobile,
                    in_dead_branch: parent_dead,
                    in_dead_mode: parent_dead_mode,
                });
                let enter = |this: &mut Self, state: PreprocBranchState| {
                    this.body_env = state.definite;
                    this.possible_env = state.possible;
                    this.possible_server_true = state.server_true;
                    this.possible_server_false = state.server_false;
                    this.possible_mobile = state.mobile;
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
                self.possible_mobile = parent_mobile;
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
                if !self.in_dead_branch && !self.in_dead_mode {
                    let body = Arc::clone(&self.body);
                    if let Some((callee_name, _)) =
                        crate::type_literal::type_ctor_literal(&body, expr_id.to_idx())
                    {
                        if !self.is_guard_call_shadowed(callee_name) {
                            self.platform_type_ctor_calls.insert(expr_id);
                        }
                    }
                }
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
                    self.form_member_field(ExprId::from_idx(*base), base_ty, field)
                {
                    if let crate::field_enum::FieldOrigin::PlatformProperty { env } = info.origin {
                        self.check_member_env(expr_id, field, env, EnvMemberKind::Property);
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
                        || self.closed_form_data_field_receiver(
                            base_id,
                            base_ty,
                            &obj_resolver,
                            field,
                        )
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

            Expr::Await { expr } => {
                let inner = self.infer_expr(ExprId::from_idx(*expr));
                crate::platform_type_name::unwrap_awaited_promise(self.db, inner)
            }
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
        let ty = if self.body.is_await_expression(expr_id.to_idx()) {
            crate::platform_type_name::unwrap_awaited_promise(self.db, ty)
        } else {
            ty
        };
        self.expr_types.insert(expr_id, ty);
        ty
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
