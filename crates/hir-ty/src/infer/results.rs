use super::*;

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
            + map_table_bytes::<ExprId, ()>(r.platform_type_ctor_calls.len())
            + map_table_bytes::<ExprId, Vec<hir_def::MethodId>>(r.user_call_targets.len())
            + r.user_call_targets
                .values()
                .map(|targets| vec_bytes::<hir_def::MethodId>(targets.len()))
                .sum::<usize>()
            + vec_bytes::<ExprId>(r.return_expr_ids.len())
            + vec_bytes::<FormDataMetadataCall>(r.form_data_metadata_calls.len())
            + vec_bytes::<ExprId>(r.spreadsheet_style_constructors.len())
            + vec_bytes::<ExprId>(r.open_result_calls.len())
            + r.open_arg_suppressions.heap_bytes()
            + crate::static_string::result_extras_heap(
                &r.text_flow,
                r.notify_constructor_environments.len(),
                r.notify_receiver_resolutions.len(),
                r.notify_receiver_indeterminate.len(),
                query_facts_heap(&r.query_facts),
            )
    }

    pub(crate) fn module_code_inference_result_heap(v: &Arc<ModuleCodeInferenceResult>) -> usize {
        let r = &**v;
        size_of::<ModuleCodeInferenceResult>()
            + body_maps_heap(
                &r.var_types,
                &r.implicit_locals,
                &r.binding_types,
                &r.expr_types,
                r.diagnostics.len(),
                r.call_arg_bindings.len(),
            )
            + map_table_bytes::<ExprId, ()>(r.platform_type_ctor_calls.len())
            + vec_bytes::<FormDataMetadataCall>(r.form_data_metadata_calls.len())
            + vec_bytes::<ExprId>(r.spreadsheet_style_constructors.len())
            + vec_bytes::<ExprId>(r.open_result_calls.len())
            + r.open_arg_suppressions.heap_bytes()
            + crate::static_string::result_extras_heap(
                &r.text_flow,
                r.notify_constructor_environments.len(),
                r.notify_receiver_resolutions.len(),
                r.notify_receiver_indeterminate.len(),
                query_facts_heap(&r.query_facts),
            )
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

/// A changed method's return under effective inference: its type, and whether its body may
/// return a value of no known type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveReturn {
    pub ty: TypeId,
    pub open: bool,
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
pub(super) enum BareNameVerdict {
    Resolved,
    Absent,
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyInferenceResult {
    pub owner: DefWithBodyId,
    pub(crate) text_flow: TextFlow,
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
    /// All reachable user-method targets resolved at each call site (including all
    /// `#Если` variants of a local method, whereas `call_arg_bindings` carries only the
    /// primary candidate for argument checking).
    pub(crate) user_call_targets: FxHashMap<ExprId, Vec<hir_def::MethodId>>,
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
    pub(crate) form_data_metadata_calls: Vec<FormDataMetadataCall>,
    /// Sorted `ExprId`s of style constructors proven to decorate only spreadsheet documents.
    pub(crate) spreadsheet_style_constructors: Box<[ExprId]>,
    pub(crate) open_result_calls: Box<[ExprId]>,
    /// Some value the method returns may have no known type. The return type cannot say so: an
    /// unknown arm is absorbed by the concrete arms of the union, so the result typed as one
    /// reference may still hold whatever that arm produced.
    pub(crate) open_result: bool,
    /// Call sites and arguments read through open values that must not trigger argument diagnostics.
    pub(crate) open_arg_suppressions: OpenArgSuppressions,
    /// Unshadowed one-argument platform `Тип("...")` / `Type("...")` calls in this body.
    pub platform_type_ctor_calls: FxHashSet<ExprId>,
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
            user_call_targets: FxHashMap::default(),
            uncompiled_stmts: Vec::new(),
            dead_stmts: Vec::new(),
            owner_is_dead: false,
            query_facts: Default::default(),
            query_facts_incomplete: false,
            reaching_defs_incomplete: false,
            reaching_defs_work_spent: 0,
            return_expr_ids: Vec::new(),
            form_data_metadata_calls: Vec::new(),
            spreadsheet_style_constructors: Box::default(),
            open_result_calls: Box::default(),
            open_result: false,
            open_arg_suppressions: OpenArgSuppressions::default(),
            platform_type_ctor_calls: FxHashSet::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCodeInferenceResult {
    pub owner: DefWithBodyId,
    pub(super) text_flow: TextFlow,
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
    pub form_data_metadata_calls: Vec<FormDataMetadataCall>,
    pub(crate) spreadsheet_style_constructors: Box<[ExprId]>,
    pub(crate) open_result_calls: Box<[ExprId]>,
    pub(crate) open_arg_suppressions: OpenArgSuppressions,
    pub platform_type_ctor_calls: FxHashSet<ExprId>,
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
            form_data_metadata_calls: Vec::new(),
            spreadsheet_style_constructors: Box::default(),
            open_result_calls: Box::default(),
            open_arg_suppressions: OpenArgSuppressions::default(),
            platform_type_ctor_calls: FxHashSet::default(),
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
            form_data_metadata_calls: body.form_data_metadata_calls,
            spreadsheet_style_constructors: body.spreadsheet_style_constructors,
            open_result_calls: body.open_result_calls,
            open_arg_suppressions: body.open_arg_suppressions,
            platform_type_ctor_calls: body.platform_type_ctor_calls,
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

    pub fn is_spreadsheet_style_constructor(&self, expr: ExprId) -> bool {
        let list = match self {
            InferOwnerResult::Method(r) => &r.spreadsheet_style_constructors,
            InferOwnerResult::ModuleCode(r) => &r.spreadsheet_style_constructors,
        };
        list.binary_search_by_key(&expr.into_raw(), |id| id.into_raw()).is_ok()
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

    /// Zero-argument `Метаданные()` / `Metadata()` calls whose receiver holds a form-data
    /// structure on every executable path reaching the call.
    pub fn form_data_metadata_calls(&self) -> &[FormDataMetadataCall] {
        match self {
            InferOwnerResult::Method(r) => &r.form_data_metadata_calls,
            InferOwnerResult::ModuleCode(r) => &r.form_data_metadata_calls,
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

    pub(crate) fn open_result_calls(&self) -> &[ExprId] {
        match self {
            InferOwnerResult::Method(r) => &r.open_result_calls,
            InferOwnerResult::ModuleCode(r) => &r.open_result_calls,
        }
    }

    pub(crate) fn open_arg_suppressions(&self) -> &OpenArgSuppressions {
        match self {
            InferOwnerResult::Method(r) => &r.open_arg_suppressions,
            InferOwnerResult::ModuleCode(r) => &r.open_arg_suppressions,
        }
    }

    pub(crate) fn paired_base(&self) -> Option<hir_def::ModuleId> {
        self.text_flow().paired_base
    }

    pub fn is_platform_type_ctor_call(&self, expr: ExprId) -> bool {
        match self {
            InferOwnerResult::Method(r) => r.platform_type_ctor_calls.contains(&expr),
            InferOwnerResult::ModuleCode(r) => r.platform_type_ctor_calls.contains(&expr),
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
