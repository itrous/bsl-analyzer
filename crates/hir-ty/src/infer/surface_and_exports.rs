use super::*;

/// The receiver a bare name implicitly hangs off in the module being inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ImplicitSelfSurface {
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

pub(super) fn ordinary_read_surface(
    main: crate::form_self::OrdinaryFormReadMain,
) -> ImplicitSelfSurface {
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
pub(super) const UNDOCUMENTED_PLATFORM_GLOBALS: &[&str] = &[
    "КодЛокализации",
    "LocaleCode",
    "УстановитьЗаголовокПриложения",
    "SetApplicationCaption",
    "ПолучитьЗаголовокПриложения",
    "GetApplicationCaption",
    "УстановитьЗаголовокСистемы",
    "ПолучитьЗаголовокСистемы",
];

pub(super) fn is_undocumented_platform_global(name: &str) -> bool {
    UNDOCUMENTED_PLATFORM_GLOBALS.iter().any(|global| stdx::case::eq_ignore_case(global, name))
}

pub(super) fn object_platform_type_name(mdo_type: bsl_metadata::MdoType) -> Option<&'static str> {
    hir_def::ty::MetadataKind::object_kind_for(mdo_type)
        .and_then(|kind| kind.platform_prefix().or_else(|| kind.bare_platform_type()))
}

pub(super) fn implicit_receiver_platform_type_name(
    db: &dyn TypeKernelDb,
    ty: TypeId,
) -> Option<String> {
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
pub(super) fn platform_member_surface_is_complete(
    data: &bsl_platform::PlatformData,
    name: &str,
    surface: MemberSurface,
) -> bool {
    data.platform_type_member_surface_verified(name, surface)
}

/// Whether every named type is known to the platform AND attested for `surface`. One
/// unattested candidate keeps the whole set a gap: it may be the one that owns the name.
pub(super) fn platform_types_surface_attested(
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
pub(crate) fn platform_object_surface_is_closed(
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

pub(super) fn classify_bare_name_miss(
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
pub(super) struct GlobalCallableVariant {
    pub(super) method: hir_def::MethodId,
    pub(super) host: hir_def::resolver::GlobalExportHost,
}

#[derive(Debug, Clone)]
pub(super) struct GlobalCallableExport {
    pub(super) variants: Vec<GlobalCallableVariant>,
    /// Every distinct module exporting this name (global common + application), for shadowing checks.
    pub(super) all_modules: Vec<hir_def::ModuleId>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct GlobalReadableExport {
    pub(super) availability: hir_def::execution_env::EnvFlags,
}

impl<'db> InferenceContext<'db> {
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
    pub(super) fn documented_return(
        &self,
        method_id: hir_def::MethodId,
        resolved: TypeId,
    ) -> TypeId {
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
    pub(super) fn effective_local_return(&self, method_id: hir_def::MethodId) -> Option<TypeId> {
        self.effective_local_entry(method_id)
            .map(|entry| entry.ty)
            .filter(|ret| !self.is_unknown(*ret))
    }

    pub(super) fn effective_local_entry(
        &self,
        method_id: hir_def::MethodId,
    ) -> Option<EffectiveReturn> {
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
    pub(super) fn global_export_map(&mut self) -> Arc<FxHashMap<NormName, GlobalCallableExport>> {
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

    pub(super) fn global_read_export(&mut self, name: &Name) -> Option<GlobalReadableExport> {
        self.global_export_map();
        self.global_read_exports.as_ref()?.get(&NormName::intern(name.as_str())).copied()
    }

    pub(super) fn application_export_env(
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
    pub(super) fn find_reachable_local_method(
        &self,
        name: &Name,
    ) -> Option<Arc<hir_def::module_interface::MethodDecl>> {
        self.find_reachable_local_methods(name).into_iter().next()
    }

    /// Whether `name` is a reachable method of the current module (or, under weaving, its paired
    /// base) — a same-module method takes precedence over the global context, so the
    /// bare global-export and builtin paths must defer to it.
    pub(super) fn bare_module_method_exists(&self, name: &Name) -> bool {
        self.find_reachable_local_method(name).is_some()
    }

    /// Resolve a bare `Имя(...)` call against the exported methods of the visible global
    /// common modules. Returns the call's result type when `name` is such an export,
    /// running the full call contract — argument-count validation and parameter bindings —
    /// exactly as a qualified `Модуль.Имя(...)` call would, but without the qualified-only
    /// `RedundantAccessToObjectTwoLevel` lint (there is no redundant receiver to flag).
    pub(super) fn resolve_bare_global_export(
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

    pub(super) fn push_inference_diagnostic(&mut self, diag: InferenceDiagnostic) {
        let key = match &diag {
            InferenceDiagnostic::ImplicitDatabaseRead { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedName { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedMethodCall { expr, .. } => *expr,
            InferenceDiagnostic::UnresolvedBareCall { expr, .. } => *expr,
            InferenceDiagnostic::MismatchedArgCount { call_expr, .. } => *call_expr,
            InferenceDiagnostic::TypeMismatch { expr, .. }
            | InferenceDiagnostic::WrongTypeFunctionUsage { expr, .. }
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

    pub(super) fn is_object_reference(&self, ty: TypeId) -> bool {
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

    pub(super) fn platform_read_call_is_resolved(
        &self,
        callee: ExprId,
        allow_builtin: bool,
    ) -> bool {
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

    pub(super) fn is_unknown(&self, id: TypeId) -> bool {
        id == self.db.unknown()
    }

    /// The arms of `inferred` that a check proving `checked` leaves standing, or `None` when
    /// none is assignable to it. `Результат` of `Выполнить()` is a query result or
    /// `Неопределено`, and `ТипЗнч(Результат) = Тип("РезультатЗапроса")` keeps the first arm
    /// whole, columns included; a type nothing resolves proves nothing and confirms nothing.
    pub(super) fn confirmed_by_type_check(
        &self,
        inferred: TypeId,
        checked: TypeId,
    ) -> Option<TypeId> {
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
    pub(super) fn record_local_type(&mut self, name: NormName, ty: TypeId) {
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
    pub(super) fn reset_local_type(&mut self, name: NormName) {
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

    pub(super) fn is_undefined(&self, id: TypeId) -> bool {
        id == self.db.undefined()
    }

    pub(super) fn text_environments(&self) -> Option<ModeMasks> {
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
}
