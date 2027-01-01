use super::*;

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

pub(super) fn platform_global_is_callable(name: &Name) -> bool {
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

pub(super) fn proven_signature_effect(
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

pub(super) fn argument_passing_in_binding(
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

pub(super) fn signature_param_passing(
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

pub(super) fn sole_callee_of_argument(
    bindings: &[CallArgBinding],
    arg: ExprId,
) -> Option<(&CallArgBinding, usize, crate::call_resolution::CandidateId)> {
    let (binding, position) = bindings.iter().find_map(|binding| {
        binding.args.iter().position(|a| *a == arg).map(|position| (binding, position))
    })?;
    let candidate = binding.candidate.resolution.selection.sole_candidate()?;
    Some((binding, position, candidate))
}

pub(super) fn user_param_passing(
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
pub(super) fn served_help_covers_target(served: Option<&str>, target: Option<&str>) -> bool {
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

pub(super) fn const_eval_literal_index(expr: &Expr) -> Option<usize> {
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
pub(super) enum BareReceiverDispatch {
    /// Имя не принадлежит ни одной поверхности разбора: получатель остаётся
    /// неизвестным, вызов разбирается дальше как есть.
    Unhandled,
    /// Вызов разобран здесь целиком, вместе со своими диагностиками.
    Resolved(TypeId),
    /// Имя обозначает тип, и вызов на нём — обычный вызов члена: судит его
    /// общий маршрут, а не отдельная ветка.
    Receiver(TypeId),
}

pub(super) fn is_record_set_kind(kind: hir_def::ty::MetadataKind) -> bool {
    use hir_def::ty::MetadataKind;
    matches!(
        kind,
        MetadataKind::InformationRegisterRecordSet
            | MetadataKind::AccumulationRegisterRecordSet
            | MetadataKind::AccountingRegisterRecordSet
            | MetadataKind::CalculationRegisterRecordSet
    )
}

pub(super) fn is_missing_method_name_diagnostic(diag: &InferenceDiagnostic) -> bool {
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

pub(super) fn receiver_display_name(
    db: &dyn TypeKernelDb,
    receiver_ty: TypeId,
) -> Option<hir_def::Name> {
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
        // Form data of an object attribute is always ДанныеФормыСтруктура (only `Свойство`)
        // or ДанныеФормыСтруктураСКоллекцией (its fixed collection methods + `Свойство`) on
        // both client and server — never the backing object itself.
        TypeKind::FormData { kind: FormDataFacet::Structure, .. } => {
            Some(hir_def::Name::new("ДанныеФормыСтруктура"))
        }
        TypeKind::FormData { kind: FormDataFacet::StructureWithCollection, .. } => {
            Some(hir_def::Name::new("ДанныеФормыСтруктураСКоллекцией"))
        }
        _ => None,
    }
}

/// How a diagnostic names an object of this kind before the dot: the manager
/// collection where there is one, the bare platform type where there is none.
/// An external object has no collection, and a receiver without a label would
/// silence the diagnostic rather than degrade its wording.
pub(super) fn mdo_receiver_label(mdo: bsl_metadata::MdoType) -> Option<&'static str> {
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
pub(super) fn mdo_kind_to_receiver_label(kind: hir_def::ty::MetadataKind) -> Option<&'static str> {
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
        // shortcut: bundled platform facts list only a subset of selection methods
        // (omitting e.g. `Сбросить` / `НайтиСледующий`), so closing the method surface
        // for `Selection` would report false `UnresolvedMethodCall` until the corpus
        // covers the full selection method set.
        MetadataKind::Selection { .. } => return None,
    };
    mdo_receiver_label(mdo)
}
