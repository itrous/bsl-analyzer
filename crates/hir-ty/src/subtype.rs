use bsl_types::builders::Builders;
use bsl_types::display::{display_name, Locale, PlainDisplayCtx};
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{MetadataKind, TypeId, TypeKind};
use stdx::case::CaseExt;

use bsl_platform::{is_abstract_platform_family, is_platform_type_variant_of};

fn as_platform_metadata_collection(db: &dyn TypeKernelDb, ty: TypeId) -> TypeId {
    match db.lookup_type(ty) {
        TypeKind::MetadataObjectCollection(_) => {
            db.platform_object("КоллекцияОбъектовМетаданных".to_string())
        }
        _ => ty,
    }
}

pub fn is_assignable(db: &dyn TypeKernelDb, from: TypeId, to: TypeId) -> bool {
    if from == to {
        return true;
    }

    let from_kind = db.lookup_type(from);
    let to_kind = db.lookup_type(to);

    if matches!(from_kind, TypeKind::Unknown | TypeKind::Any)
        || matches!(to_kind, TypeKind::Unknown | TypeKind::Any)
    {
        return true;
    }

    if matches!(from_kind, TypeKind::Never) {
        return true;
    }

    // Имена в BSL складывают регистр. Корпусные имена сводит к канону
    // интернирование, но внекорпусному номиналу (`ДокументМенеджер`, фантом от
    // `Новый X`) канона взять неоткуда, и без этой ветки два его написания —
    // два несовместимых типа, то есть ложное несоответствие на ровном месте.
    if let (TypeKind::PlatformObject(from_facet), TypeKind::PlatformObject(to_facet)) =
        (from_kind, to_kind)
    {
        if stdx::case::eq_ignore_case(&from_facet.name, &to_facet.name) {
            return true;
        }
    }

    // Cold-kind metadata references (`Метаданные.Роли.X`, `.РегламентныеЗадания.X`, `.HTTPСервисы.X`,
    // …) are a soft, navigation-only inference. Before this type existed the expression was
    // `Unknown`, which assigns freely; keep them Unknown-like for assignability so a cold-kind
    // reference passed where a metadata object is expected (e.g.
    // `РегламентныеЗадания.НайтиПредопределенное(Метаданные.РегламентныеЗадания.X)`) never
    // manufactures a TypeMismatch. They ARE metadata objects; a precise per-kind lattice for the
    // non-manager kinds is deliberately out of scope for this soft surface.
    if matches!(
        from_kind,
        TypeKind::MetadataReference { .. } | TypeKind::MetadataReferenceCollection(_)
    ) || matches!(
        to_kind,
        TypeKind::MetadataReference { .. } | TypeKind::MetadataReferenceCollection(_)
    ) {
        return true;
    }

    // A kind-aware metadata collection (`Метаданные.Справочники`) is assigned exactly as the
    // platform `КоллекцияОбъектовМетаданных` it refines: learning its element kind must neither
    // turn into a mismatch where that platform type is expected nor hide a real one.
    if matches!(from_kind, TypeKind::MetadataObjectCollection(_))
        || matches!(to_kind, TypeKind::MetadataObjectCollection(_))
    {
        return is_assignable(
            db,
            as_platform_metadata_collection(db, from),
            as_platform_metadata_collection(db, to),
        );
    }

    if let TypeKind::Union(parts) = from_kind {
        return parts.iter().all(|p| is_assignable(db, *p, to));
    }
    if let TypeKind::Union(parts) = to_kind {
        return parts.iter().any(|p| is_assignable(db, from, *p));
    }

    // Any structure is assignable to any structure annotation regardless of inferred keys: BSL
    // structures are dynamic dictionaries, so a key set is a soft completion aid, never a subtyping
    // constraint. (Without this, an inferred `Структура(k1, k2)` would not match a plain `Структура`
    // parameter — they are distinct interned types — manufacturing TypeMismatch false positives.)
    if matches!(from_kind, TypeKind::Structure(_)) && matches!(to_kind, TypeKind::Structure(_)) {
        return true;
    }

    // Documented keys describe values, not a different kind of map: a keyed and a plain map are
    // compared by their key and value types alone.
    if let (TypeKind::Map(from_map), TypeKind::Map(to_map)) = (from_kind, to_kind) {
        if from_map.entries.is_some() || to_map.entries.is_some() {
            return is_assignable(
                db,
                db.map(from_map.key, from_map.value),
                db.map(to_map.key, to_map.value),
            );
        }
    }

    if matches!(from_kind, TypeKind::Null) && is_ref_kind(to_kind) {
        return true;
    }

    if matches!(to_kind, TypeKind::AnyRef) && is_any_ref_member(from_kind) {
        return true;
    }
    if let TypeKind::AnyMetadataRef { mdo_type } = to_kind {
        if let TypeKind::MetadataRef(facet) = from_kind {
            if facet.kind.ref_mdo_type() == Some(*mdo_type) {
                return true;
            }
        }
    }

    if is_tabular_row_bridge(from_kind, to_kind) {
        return true;
    }

    if is_spreadsheet_area_bridge(from_kind, to_kind) {
        return true;
    }

    if is_value_table_bridge(from_kind, to_kind) {
        return true;
    }

    if is_query_result_selection_bridge(from_kind, to_kind) {
        return true;
    }

    if is_concrete_to_generic_platform_bridge(from_kind, to_kind) {
        return true;
    }

    if is_platform_object_supertype_bridge(from_kind, to_kind) {
        return true;
    }

    // A specific common module is a `ОбщийМодуль` — the platform supertype of every common
    // module, which carries no fixed interface of its own. Passing a concrete module where a
    // `ОбщийМодуль` parameter is annotated (the SSL delegation idiom: a module handed to a
    // client/server helper as the call source) is sound Liskov substitution.
    if matches!(from_kind, TypeKind::CommonModule(_)) {
        if let TypeKind::PlatformObject(facet) = to_kind {
            if stdx::case::eq_ignore_case(&facet.name, "ОбщийМодуль")
                || stdx::case::eq_ignore_case(&facet.name, "CommonModule")
            {
                return true;
            }
        }
    }

    if is_array_bridge(db, from_kind, to_kind) {
        return true;
    }

    if matches!(from_kind, TypeKind::ThisObject { .. } | TypeKind::ThisManager { .. }) {
        if let Some(coerced) = crate::this_object::coerce_to_metadata_ref_id(db, from) {
            if is_assignable(db, coerced, to) {
                return true;
            }
        }
    }

    if let (TypeKind::Function(from_fn), TypeKind::Function(to_fn)) = (from_kind, to_kind) {
        if from_fn.params.len() != to_fn.params.len() {
            return false;
        }
        let params_ok = from_fn
            .params
            .iter()
            .zip(to_fn.params.iter())
            .all(|(from_p, to_p)| is_assignable(db, to_p.ty, from_p.ty));
        return params_ok && is_assignable(db, from_fn.returns, to_fn.returns);
    }

    false
}

/// Metadata kinds that belong to `ЛюбаяСсылка` / `AnyRef`.
/// Registers carry record keys (`*КлючЗаписи`), not references, even though
/// `MetadataKind` uses `*RegisterRef` for uniform metadata lookup.
fn is_any_ref_mdo_type(mdo: bsl_metadata::MdoType) -> bool {
    use bsl_metadata::MdoType;
    matches!(
        mdo,
        MdoType::Catalog
            | MdoType::Document
            | MdoType::Enum
            | MdoType::Task
            | MdoType::BusinessProcess
            | MdoType::ExchangePlan
            | MdoType::ChartOfAccounts
            | MdoType::ChartOfCharacteristicTypes
            | MdoType::ChartOfCalculationTypes
    )
}

fn is_any_ref_member(kind: &TypeKind) -> bool {
    match kind {
        TypeKind::MetadataRef(facet) => facet.kind.ref_mdo_type().is_some_and(is_any_ref_mdo_type),
        TypeKind::AnyMetadataRef { mdo_type } => is_any_ref_mdo_type(*mdo_type),
        TypeKind::AnyRef => true,
        _ => false,
    }
}

fn is_ref_kind(kind: &TypeKind) -> bool {
    match kind {
        TypeKind::MetadataRef(facet) => facet.kind.ref_mdo_type().is_some(),
        TypeKind::AnyMetadataRef { .. } | TypeKind::AnyRef => true,
        _ => false,
    }
}

pub fn is_ref_ty(db: &dyn TypeKernelDb, ty: TypeId) -> bool {
    is_ref_kind(db.lookup_type(ty))
}

fn is_tabular_row_bridge(a: &TypeKind, b: &TypeKind) -> bool {
    fn is_row_metadata_ref(ty: &TypeKind) -> bool {
        matches!(
            ty,
            TypeKind::MetadataRef(facet)
                if matches!(facet.kind, MetadataKind::TabularSectionRow { .. })
        )
    }
    fn is_row_platform_object(ty: &TypeKind) -> bool {
        matches!(ty, TypeKind::PlatformObject(facet)
            if crate::platform_type_name::is_row_like_platform_type_name(&facet.name))
    }
    (is_row_metadata_ref(a) && is_row_platform_object(b))
        || (is_row_platform_object(a) && is_row_metadata_ref(b))
}

/// Both sides are `ТаблицаЗначений`. The projection — best-effort column tracking
/// recovered from query/form inference — is metadata, not a distinct type: a value
/// with a concrete projection IS a `ТаблицаЗначений`, so it satisfies a parameter
/// documented as the bare type (projection `None`), which is how `Выгрузить()`
/// feeding a `Неопределено | ТаблицаЗначений` slot must be admitted. When BOTH
/// sides carry a projection, require equality so genuinely different inferred
/// shapes still surface. Soundness is symmetric (one BSL type), so this lives in
/// `is_assignable`, not just argument-position coercion.
fn is_value_table_bridge(from: &TypeKind, to: &TypeKind) -> bool {
    let (TypeKind::ValueTable(a), TypeKind::ValueTable(b)) = (from, to) else {
        return false;
    };
    match (&a.projection, &b.projection) {
        (None, _) | (_, None) => true,
        (Some(pa), Some(pb)) => pa == pb,
    }
}

/// Both sides are `ВыборкаИзРезультатаЗапроса` or both are `РезультатЗапроса` (either the
/// kernel projection variant or its nominal `PlatformObject`). Like `Structure` keys and `Map`
/// entries above, a projection is soft/partial column tracking on the same BSL runtime type and
/// never manufactures a type mismatch between two values of that type.
fn is_query_result_selection_bridge(from: &TypeKind, to: &TypeKind) -> bool {
    fn is_selection(kind: &TypeKind) -> bool {
        matches!(kind, TypeKind::QueryResultSelection(_))
            || matches!(
                kind,
                TypeKind::PlatformObject(f)
                    if platform_name_eq_ci(
                        &f.name,
                        "ВыборкаИзРезультатаЗапроса",
                        "QueryResultSelection",
                    )
            )
    }
    fn is_result(kind: &TypeKind) -> bool {
        matches!(kind, TypeKind::QueryResult(_))
            || matches!(
                kind,
                TypeKind::PlatformObject(f)
                    if platform_name_eq_ci(&f.name, "РезультатЗапроса", "QueryResult")
            )
    }
    (is_selection(from) && is_selection(to)) || (is_result(from) && is_result(to))
}

/// `ТабличныйДокумент.ПолучитьОбласть(…)` returns `ТабличныйДокумент` (so the
/// platform documents it), while callees document the receiving parameter as
/// `ОбластьЯчеекТабличногоДокумента` — the canonical print pattern passes one
/// into the other. One direction only: an area value flows into an
/// area-documented slot; nothing area-typed is admitted where a full
/// spreadsheet document is required.
fn is_spreadsheet_area_bridge(from: &TypeKind, to: &TypeKind) -> bool {
    fn is_spreadsheet(t: &TypeKind) -> bool {
        matches!(t, TypeKind::PlatformObject(facet)
            if platform_name_eq_ci(&facet.name, "ТабличныйДокумент", "SpreadsheetDocument"))
    }
    fn is_area(t: &TypeKind) -> bool {
        matches!(t, TypeKind::PlatformObject(facet)
        if platform_name_eq_ci(
            &facet.name,
            "ОбластьЯчеекТабличногоДокумента",
            "SpreadsheetDocumentRange",
        ))
    }
    is_spreadsheet(from) && is_area(to)
}

/// BSL identifiers are case-insensitive and doc authors spell platform names
/// in arbitrary case; `eq_ignore_ascii_case` folds only ASCII, so Cyrillic
/// names need the full Unicode lowercase fold.
fn platform_name_eq_ci(actual: &str, ru: &str, en: &str) -> bool {
    actual.eq_ignore_ascii_case(en) || actual.fold_lower() == ru.fold_lower()
}

/// Vendor docs widely annotate parameters with a GENERIC platform name —
/// ДокументМенеджер, СправочникОбъект, ТабличнаяЧасть, ДанныеФормыСтруктура —
/// while the call site passes the concretely typed value, and by platform
/// semantics the concrete value IS the generic (`Документы.X` is a
/// `ДокументМенеджер`). One direction only: a generic value is never admitted
/// where a concrete one is required, and concrete-vs-other-concrete keeps
/// firing.
fn is_concrete_to_generic_platform_bridge(from: &TypeKind, to: &TypeKind) -> bool {
    let TypeKind::PlatformObject(to_facet) = to else {
        return false;
    };
    let matches = |(ru, en): (&str, &str)| platform_name_eq_ci(&to_facet.name, ru, en);
    match from {
        TypeKind::ObjectManager(f) => generic_manager_names(f.mdo).is_some_and(matches),
        TypeKind::ThisManager { owner, .. } => {
            generic_manager_names(owner.mdo_type).is_some_and(matches)
        }
        TypeKind::ThisObject { owner, .. } => {
            generic_object_names(owner.mdo_type).is_some_and(matches)
        }
        TypeKind::FormData { kind, .. } => {
            let en = match kind {
                bsl_types::facet::FormDataFacet::Structure => "FormDataStructure",
                bsl_types::facet::FormDataFacet::Collection => "FormDataCollection",
                bsl_types::facet::FormDataFacet::StructureWithCollection => {
                    "FormDataStructureAndCollection"
                }
                bsl_types::facet::FormDataFacet::Tree => "FormDataTree",
            };
            matches((kind.platform_type_name(), en))
        }
        TypeKind::MetadataRef(f) => match f.kind {
            MetadataKind::TabularSection { .. } => matches(("ТабличнаяЧасть", "TabularSection")),
            MetadataKind::ConstantValueManager => {
                matches(("КонстантаМенеджерЗначения", "ConstantValueManager"))
            }
            MetadataKind::QueueMessage => matches(("ОчередьСообщение", "QueueMessage")),
            MetadataKind::Selection { parent } => {
                MetadataKind::selection_type_names(parent).is_some_and(matches)
            }
            kind => object_mdo_of_kind(kind).and_then(generic_object_names).is_some_and(matches),
        },
        TypeKind::FormControl { kind, .. } => {
            generic_form_control_names(*kind).is_some_and(matches)
        }
        _ => false,
    }
}

/// A form control (`Элементы.<имя>`) IS its generic platform type —
/// `Элементы.Список` is a `ТаблицаФормы`, an input field is a `ПолеФормы` —
/// while БСП command/handler helpers document the parameter with that generic
/// name. One direction only, like the manager/object generics above.
fn generic_form_control_names(
    kind: bsl_types::facet::FormElementFacet,
) -> Option<(&'static str, &'static str)> {
    crate::platform_type_name::form_control_name_for(kind)
}

/// `УправляемаяФорма`/`ManagedForm` is the version-older NAME of the managed
/// form whose current name is `ФормаКлиентскогоПриложения`/`ClientApplicationForm`
/// — the same runtime type (the platform dump carries the whole surface on the
/// new name and leaves the old name an empty alias). БСП helpers still annotate
/// parameters with the deprecated name while the call site passes the form
/// module's `ЭтотОбъект`. Both sides are plain `PlatformObject` names, so
/// `is_concrete_to_generic_platform_bridge` (which keys on richer `from` kinds)
/// cannot express this. One direction only.
///
/// Deliberately NOT here, despite looking similar:
/// - `ФормаКлиентскогоПриложения` → `Форма`. `Форма` is the legacy ORDINARY-form
///   type, a different paradigm with members the managed form lacks (`Обновить`,
///   `ПодключитьОбработчикИзмененияДанных`, `Стиль`, `ЭлементыФормы`, …); a
///   parameter genuinely typed `Форма` is a stale/loose annotation, not a
///   supertype the managed form satisfies.
/// - `ВсеЭлементыФормы` → `ЭлементыФормы`. Not a subtype relation — `ЭлементыФормы`
///   has `Получить`/`Индекс` that `ВсеЭлементыФормы` lacks (it carries the
///   mutators `Добавить`/`Удалить`/… instead).
fn is_platform_object_supertype_bridge(from: &TypeKind, to: &TypeKind) -> bool {
    let (TypeKind::PlatformObject(from_facet), TypeKind::PlatformObject(to_facet)) = (from, to)
    else {
        return false;
    };
    // The platform dump qualifies a concrete variant of a family with a colon —
    // `ОбъектМетаданных: HTTPСервис`, `ОбъектМетаданных: Документ`, … (e.g. every member of
    // the `Метаданные.НайтиПоТипу` return union). Such a phantom IS the generic family it
    // qualifies, so it is assignable to the bare `ОбъектМетаданных` a doc comment annotates.
    // One direction only — the bare generic carries no colon and never matches as `from`.
    if let Some((prefix, _specific)) = from_facet.name.split_once(':') {
        if stdx::case::eq_ignore_case(&to_facet.name, prefix.trim()) {
            return true;
        }
    }
    if is_platform_type_variant_of(&from_facet.name, &to_facet.name) {
        return true;
    }
    const SUPERTYPES: &[(&str, &str, &str, &str)] = &[(
        "ФормаКлиентскогоПриложения",
        "ClientApplicationForm",
        "УправляемаяФорма",
        "ManagedForm",
    )];
    SUPERTYPES.iter().any(|(sub_ru, sub_en, sup_ru, sup_en)| {
        platform_name_eq_ci(&from_facet.name, sub_ru, sub_en)
            && platform_name_eq_ci(&to_facet.name, sup_ru, sup_en)
    })
}

fn object_mdo_of_kind(kind: MetadataKind) -> Option<bsl_metadata::MdoType> {
    use bsl_metadata::MdoType as M;
    match kind {
        MetadataKind::CatalogObject => Some(M::Catalog),
        MetadataKind::DocumentObject => Some(M::Document),
        MetadataKind::TaskObject => Some(M::Task),
        MetadataKind::BusinessProcessObject => Some(M::BusinessProcess),
        MetadataKind::ExchangePlanObject => Some(M::ExchangePlan),
        MetadataKind::ChartOfAccountsObject => Some(M::ChartOfAccounts),
        MetadataKind::DataProcessorObject => Some(M::DataProcessor),
        MetadataKind::ReportObject => Some(M::Report),
        MetadataKind::ExternalDataProcessorObject => Some(M::ExternalDataProcessor),
        MetadataKind::ExternalReportObject => Some(M::ExternalReport),
        MetadataKind::ChartOfCharacteristicTypesObject => Some(M::ChartOfCharacteristicTypes),
        MetadataKind::ChartOfCalculationTypesObject => Some(M::ChartOfCalculationTypes),
        _ => None,
    }
}

fn generic_manager_names(mdo: bsl_metadata::MdoType) -> Option<(&'static str, &'static str)> {
    crate::platform_type_name::manager_name_for(mdo)
}

fn generic_object_names(mdo: bsl_metadata::MdoType) -> Option<(&'static str, &'static str)> {
    crate::platform_type_name::object_name_for(mdo)
}

fn is_array_bridge(db: &dyn TypeKernelDb, from: &TypeKind, to: &TypeKind) -> bool {
    match (from, to) {
        (TypeKind::Array(a), TypeKind::Array(b)) => match (a.element, b.element) {
            (Some(_), None) | (None, Some(_)) => true,
            (Some(ae), Some(be)) => is_assignable(db, ae, be),
            (None, None) => false,
        },
        _ => false,
    }
}

pub fn is_coercible_to(db: &dyn TypeKernelDb, from: TypeId, to: TypeId) -> bool {
    is_coercible_to_inner(db, from, to, false)
}

/// Argument-position coercion that also applies the БСП `ЭтотОбъект → ЛюбаяСсылка` convention
/// when the callee parameter comes from a doc comment (`from_doc_comment == true`) — both for a
/// direct `ЭтотОбъект` argument and inside inferred unions like `ЭтотОбъект | Ссылка`.
pub(crate) fn is_coercible_to_for_signature(
    db: &dyn TypeKernelDb,
    from: TypeId,
    to: TypeId,
    from_doc_comment: bool,
) -> bool {
    is_coercible_to_inner(db, from, to, from_doc_comment)
}

fn is_coercible_to_inner(
    db: &dyn TypeKernelDb,
    from: TypeId,
    to: TypeId,
    allow_doc_this_object_ref: bool,
) -> bool {
    if matches!(db.lookup_type(to), TypeKind::String(_)) {
        return true;
    }
    // A number in a Boolean slot is converted by the platform: measured on 8.3.27.2214
    // against two platform methods (a manager's FindByCode, СтрРазделить), both accept
    // 0 and 5. Argument-position policy only, NOT subtype truth: a number is not a
    // Boolean in the lattice, so is_assignable keeps them apart. Number only: how
    // strictly a Boolean slot treats other types differs from method to method.
    if matches!(db.lookup_type(from), TypeKind::Number(_)) && slot_admits_boolean(db, to) {
        return true;
    }
    // `СообщитьПользователю` and friends in БСП document the parameter as `ЛюбаяСсылка` yet are
    // canonically called with `ЭтотОбъект` from a reference-bearing object module — the helper
    // resolves the object to its ref internally. Applies only to doc-commented user signatures
    // (never to platform APIs like `Новый МоментВремени`) and only when the owner metadata kind
    // has a reference type.
    if allow_doc_this_object_ref
        && matches!(
            db.lookup_type(from),
            TypeKind::ThisObject { owner, .. } if is_any_ref_mdo_type(owner.mdo_type)
        )
        && slot_admits_any_ref(db, to)
    {
        return true;
    }
    // A document/catalog tabular section shares the whole row API with
    // ТаблицаЗначений (НайтиСтроки, Добавить, Итог, Свернуть, indexing), and
    // vendor helpers that fill or scan a named column routinely document the
    // slot as the bare ТаблицаЗначений (alone or as a union member) yet are
    // called with `Объект.<ТЧ>`. This is argument-position policy, NOT subtype
    // truth: a tabular section is NOT a ValueTable in the lattice (it lacks the
    // column surface — Колонки, Индексы, Скопировать), so is_assignable keeps
    // them distinct and function variance stays sound; only at the call
    // boundary do we admit the idiom. One direction only — a real ТаблицаЗначений
    // is never accepted where a concrete tabular section is required.
    if matches!(db.lookup_type(from), TypeKind::MetadataRef(facet)
        if matches!(facet.kind, MetadataKind::TabularSection { .. }))
        && to_admits_bare_value_table(db, to)
    {
        return true;
    }
    // A form item whose kind is unknown (`ЭлементФормы`, unmapped form tag, or a platform union of
    // generic item kinds like `Элементы.Найти`/`Добавить`/iteration) may be the kind the slot
    // admits; concrete XML `FormControl` variants in a branch union are NOT relaxed here.
    // Argument-position policy only: in the lattice the broader/union type stays wider.
    if is_form_item_choice(db, from, to) {
        return true;
    }
    // Abstract platform families (`УзелHTML`, `УзелDOM`, `КомпонентаСхемыXML`, …) only describe
    // what a value can do: the value itself is one of the variants. Where the slot names one of
    // them, the author knows which it is. Concrete bases (`Поток`, `ОбъектЗаписиXML`) have
    // standalone runtime values without a variant's extra members and are excluded via
    // `is_abstract_platform_family`. Argument-position policy only.
    if let TypeKind::PlatformObject(facet) = db.lookup_type(from) {
        if is_abstract_platform_family(&facet.name) && slot_admits_variant_of(db, to, &facet.name) {
            return true;
        }
    }
    // An argument of a union type is an over-approximation: at runtime exactly
    // one member flows in. Yet a blanket "any member fits" rule would mask
    // real bugs (a dynamic РезультатЗапроса.Выгрузить yields ТаблицаЗначений |
    // ДеревоЗначений, and loading the tree arm into a ТабличнаяЧасть is a
    // genuine error), so acceptance is narrow:
    // - «flag» members (Неопределено/Null) must EACH fit on their own —
    //   passing a maybe-absent value into a slot that does not admit absence
    //   is exactly the bug this check exists to catch;
    // - of the regular members one must fit, and every non-fitting regular
    //   member must be ДвоичныеДанные: that is the template-payload ambiguity
    //   (ПолучитьМакет returns ДвоичныеДанные | ТабличныйДокумент and the
    //   author knows the template's kind), where flagging the canonical print
    //   flow is noise. Any other non-fitting alternative keeps the call
    //   flagged.
    // This is argument-position policy, NOT subtype truth: is_assignable
    // keeps the sound all-members rule that function variance relies on.
    if let TypeKind::Union(parts) = db.lookup_type(from) {
        let mut has_regular = false;
        let mut some_regular_fits = false;
        let mut nonfitting_regular_all_binary = true;
        for part in parts.iter() {
            let part_kind = db.lookup_type(*part);
            if matches!(part_kind, TypeKind::Undefined | TypeKind::Null) {
                if !is_assignable(db, *part, to) {
                    return false;
                }
            } else {
                has_regular = true;
                if is_coercible_to_inner(db, *part, to, allow_doc_this_object_ref) {
                    some_regular_fits = true;
                } else if !is_binary_data(part_kind) {
                    nonfitting_regular_all_binary = false;
                }
            }
        }
        return !has_regular || (some_regular_fits && nonfitting_regular_all_binary);
    }
    is_assignable(db, from, to)
}

/// Whether the value sets of `expected` and `actual` share a member, compared by what the types
/// are called (including when an `actual` member is a platform variant of an `expected` family):
/// distinct internal types can share a name (a doc-derived nominal type and the inferred platform
/// one), and a variant of a broader family fits that family.
///
/// Compares the members of the union itself. The printed label of the whole type cannot be
/// split back into them, because a union nested inside a member prints with the same
/// separator (`ПолеФормы:Реквизит -> Число | Строка` is one form control). The labels use one
/// fixed locale so that the answer does not depend on the language of the message.
pub fn type_sets_overlap(db: &dyn TypeKernelDb, expected: TypeId, actual: TypeId) -> bool {
    let expected_members = union_members(db, expected);
    let actual_members = union_members(db, actual);
    if actual_members.iter().any(|&a| {
        expected_members
            .iter()
            .any(|&e| is_tabular_row_bridge(db.lookup_type(a), db.lookup_type(e)))
    }) {
        return true;
    }
    let expected = member_labels(db, expected);
    let actual = member_labels(db, actual);
    actual.iter().any(|actual_label| {
        expected.iter().any(|expected_label| {
            actual_label == expected_label
                || is_platform_type_variant_of(actual_label, expected_label)
        })
    })
}

fn union_members(db: &dyn TypeKernelDb, ty: TypeId) -> Vec<TypeId> {
    match db.lookup_type(ty) {
        TypeKind::Union(members) => {
            members.iter().flat_map(|member| union_members(db, *member)).collect()
        }
        _ => vec![ty],
    }
}

fn member_labels(db: &dyn TypeKernelDb, ty: TypeId) -> Vec<String> {
    match db.lookup_type(ty) {
        TypeKind::Union(members) => {
            members.iter().flat_map(|member| member_labels(db, *member)).collect()
        }
        // The stored name is the Russian one, except for namesakes: those print alike but
        // keep an English alias, because they are distinct types.
        TypeKind::PlatformObject(facet) => vec![facet.name.to_string()],
        kind => {
            let ctx = PlainDisplayCtx { locale: Locale::Ru, precision_visible: false };
            vec![display_name(kind, &ctx, db)]
        }
    }
}

/// Whether a union the documentation gave fits a slot that admits one of its
/// members. Documentation lists what may come in, and an author who passes such
/// a value where one listed variant is expected chose that variant. This is
/// argument-position policy for a value whose type came from documentation, not
/// lattice truth: [`is_coercible_to`] keeps judging a union of unknown origin —
/// one the analyzer computed — by its stricter rule.
pub fn is_coercible_documented_union(db: &dyn TypeKernelDb, from: TypeId, to: TypeId) -> bool {
    match db.lookup_type(from) {
        TypeKind::Union(parts) => parts.iter().any(|part| is_coercible_to(db, *part, to)),
        _ => false,
    }
}

/// A parameter slot accepts the bare ТаблицаЗначений — directly or as one
/// member of a documented union (`ТаблицаЗначений, РезультатЗапроса, …`).
/// Projected value tables never reach parameter position (doc types lower with
/// projection `None`); a carried projection therefore signals an inferred,
/// column-shaped target the tabular section is not proven to satisfy, so it is
/// excluded.
fn to_admits_bare_value_table(db: &dyn TypeKernelDb, to: TypeId) -> bool {
    match db.lookup_type(to) {
        TypeKind::ValueTable(facet) => facet.projection.is_none(),
        TypeKind::Union(parts) => parts.iter().any(|p| to_admits_bare_value_table(db, *p)),
        _ => false,
    }
}

/// The slot itself, or one member of a union (`Булево, Неопределено`), is Boolean.
fn slot_admits_boolean(db: &dyn TypeKernelDb, to: TypeId) -> bool {
    match db.lookup_type(to) {
        TypeKind::Boolean => true,
        TypeKind::Union(parts) => parts.iter().any(|p| slot_admits_boolean(db, *p)),
        _ => false,
    }
}

fn is_binary_data(kind: &TypeKind) -> bool {
    matches!(kind, TypeKind::PlatformObject(facet)
        if platform_name_eq_ci(&facet.name, "ДвоичныеДанные", "BinaryData"))
}

/// The slot itself, or one member of a documented union, is a variant of the platform type `base`.
fn slot_admits_variant_of(db: &dyn TypeKernelDb, to: TypeId, base: &str) -> bool {
    match db.lookup_type(to) {
        TypeKind::Union(parts) => parts.iter().any(|p| slot_admits_variant_of(db, *p, base)),
        TypeKind::PlatformObject(facet) => is_platform_type_variant_of(&facet.name, base),
        _ => false,
    }
}

/// The slot itself, or one member of a union (`ЛюбаяСсылка, Неопределено`), is `ЛюбаяСсылка`.
fn slot_admits_any_ref(db: &dyn TypeKernelDb, to: TypeId) -> bool {
    match db.lookup_type(to) {
        TypeKind::AnyRef => true,
        TypeKind::Union(parts) => parts.iter().any(|p| slot_admits_any_ref(db, *p)),
        _ => false,
    }
}

/// Bitmask of the five managed form-item kinds returned by `ВсеЭлементыФормы.{Найти,Добавить,Вставить}`
/// and iteration over `Элементы`. Requiring the full set distinguishes a platform lookup/creation
/// of unknown kind from a branch union of a few concrete kinds (such as `ПолеФормы | ДекорацияФормы`
/// from two `Элементы.Добавить(..., Тип("…"))` calls).
const MANAGED_FORM_ITEM_MASK: u8 = (1 << 5) - 1;

fn managed_form_item_bit(kind: &TypeKind) -> Option<u8> {
    use bsl_metadata::FormElementKind as K;
    let TypeKind::PlatformObject(facet) = kind else {
        return None;
    };
    [K::Field, K::Group, K::Table, K::Button, K::Decoration].iter().enumerate().find_map(
        |(idx, k)| {
            let (ru, en) = crate::platform_type_name::form_control_name_for(*k)?;
            platform_name_eq_ci(&facet.name, ru, en).then_some(1u8 << idx)
        },
    )
}

/// Whether a form item of unknown kind (`ЭлементФормы`, unmapped form tag, or the full platform
/// union of managed item kinds returned by `Элементы.Найти` / `Элементы.Добавить` / iteration)
/// fits `to`. Narrow branch unions of concrete kinds (XML `FormControl` or literal
/// `Элементы.Добавить(..., Тип("…"))`) and any non-item alternatives (`Неопределено`, …) must
/// satisfy `is_assignable` on their own.
pub(crate) fn is_form_item_choice(db: &dyn TypeKernelDb, from: TypeId, to: TypeId) -> bool {
    let from_kind = db.lookup_type(from);
    if is_unknown_kind_form_item(from_kind) {
        return slot_admits_form_item(db, to);
    }
    let TypeKind::Union(parts) = from_kind else {
        return false;
    };
    let mut seen_kinds = 0u8;
    let mut an_item_fits = false;
    for part in parts.iter() {
        let part_kind = db.lookup_type(*part);
        if is_unknown_kind_form_item(part_kind) {
            seen_kinds = MANAGED_FORM_ITEM_MASK;
            an_item_fits |= slot_admits_form_item(db, to);
        } else if let Some(bit) = managed_form_item_bit(part_kind) {
            seen_kinds |= bit;
            an_item_fits |= is_assignable(db, *part, to);
        } else if is_generic_form_item_kind(part_kind) {
            an_item_fits |= is_assignable(db, *part, to);
        } else if !is_assignable(db, *part, to) {
            return false;
        }
    }
    seen_kinds == MANAGED_FORM_ITEM_MASK && an_item_fits
}

/// The slot itself, or one member of a documented union, admits a form item.
fn slot_admits_form_item(db: &dyn TypeKernelDb, to: TypeId) -> bool {
    match db.lookup_type(to) {
        TypeKind::Union(parts) => parts.iter().any(|p| slot_admits_form_item(db, *p)),
        kind => {
            is_generic_form_item_kind(kind)
                || matches!(kind, TypeKind::FormControl { .. })
                || is_unknown_kind_form_item(kind)
        }
    }
}

/// A form item whose kind is not known: a control of a tag the form reader does
/// not map, or the platform base type `ЭлементФормы` named in a doc comment.
fn is_unknown_kind_form_item(kind: &TypeKind) -> bool {
    match kind {
        TypeKind::FormControl { kind, .. } => {
            crate::platform_type_name::form_control_name_for(*kind).is_none()
        }
        TypeKind::PlatformObject(facet) => {
            platform_name_eq_ci(&facet.name, "ЭлементФормы", "FormControl")
        }
        _ => false,
    }
}

fn is_generic_form_item_kind(kind: &TypeKind) -> bool {
    matches!(
        kind,
        TypeKind::PlatformObject(facet)
            if crate::platform_type_name::is_form_control_type_name(&facet.name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_types::builders::Builders;
    use bsl_types::facet::{ArgArity, FunctionFacet, FunctionOrigin, ParamPassing, ParamSpec};
    use bsl_types::testing::InMemoryDb;
    use std::sync::Arc;

    #[test]
    fn type_sets_overlap_by_member_not_by_substring_of_the_label() {
        let db = InMemoryDb::new();
        let number = db.number(None, None);
        let string = db.string(None, false);
        let undefined = db.undefined();
        let boolean = db.boolean();
        let formatted = db.platform_object("ФорматированнаяСтрока".to_string());

        let number_or_undefined = db.union(vec![number, undefined]);
        let string_or_undefined = db.union(vec![string, undefined]);
        let boolean_or_string = db.union(vec![boolean, string]);
        let formatted_or_string = db.union(vec![formatted, string]);

        assert!(type_sets_overlap(&db, boolean_or_string, formatted_or_string));
        assert!(type_sets_overlap(&db, number, number_or_undefined));
        assert!(type_sets_overlap(&db, string, string));
        assert!(!type_sets_overlap(&db, number, undefined));
        assert!(!type_sets_overlap(&db, number, string_or_undefined));
        assert!(!type_sets_overlap(&db, string, formatted));
    }

    #[test]
    fn type_sets_overlap_tells_platform_namesakes_apart() {
        // Both print as `ЭлементыФормы`, yet they are distinct types with distinct members.
        let db = InMemoryDb::new();
        let form_items = db.platform_object("FormItems".into());
        let controls = db.platform_object("Controls".into());
        let controls_or_string = db.union(vec![controls, db.string(None, false)]);

        assert!(!is_coercible_to(&db, controls_or_string, form_items));
        assert!(!type_sets_overlap(&db, form_items, controls_or_string));
        assert!(type_sets_overlap(&db, form_items, form_items));
    }

    #[test]
    fn type_sets_overlap_does_not_look_inside_a_member() {
        let db = InMemoryDb::new();
        let number = db.number(None, None);
        let string = db.string(None, false);
        let array_of_either = db.array(Some(db.union(vec![number, string])));

        assert!(!type_sets_overlap(&db, string, array_of_either));
        assert!(type_sets_overlap(&db, array_of_either, array_of_either));
    }

    #[test]
    fn type_sets_overlap_ignores_the_precision_the_message_does_not_print() {
        let db = InMemoryDb::new();
        assert!(type_sets_overlap(&db, db.number(None, None), db.number(Some(10), Some(2))));
    }

    fn fn_ty(db: &dyn TypeKernelDb, params: Vec<TypeId>, ret: TypeId) -> TypeId {
        let params: Arc<[ParamSpec]> = params
            .into_iter()
            .enumerate()
            .map(|(idx, ty)| {
                ParamSpec::new(format!("p{}", idx + 1), ty, ParamPassing::ByRef, false)
            })
            .collect();
        db.function(FunctionFacet::new(
            params.clone(),
            vec![None; params.len()].into(),
            params.len() as u16,
            ArgArity::Fixed(params.len() as u16),
            ret,
            FunctionOrigin::Unknown,
        ))
    }

    fn metadata_ref_id(db: &dyn TypeKernelDb, kind: MetadataKind, name: &str) -> TypeId {
        db.metadata_ref(kind, name.to_string(), &bsl_types::testing::RootConfigCtx)
    }

    #[test]
    fn cold_kind_metadata_reference_is_soft_assignable() {
        use bsl_types::kind::MetadataReferenceKind;
        let db = InMemoryDb::default();

        let job = db.metadata_reference(MetadataReferenceKind::ScheduledJob, "X".into());
        let roles = db.metadata_reference_collection(MetadataReferenceKind::Role);
        let any_meta = db.any_metadata_ref(bsl_metadata::MdoType::Catalog);
        let cat_ref = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        let string = db.string(None, false);

        // A cold-kind reference passed where a metadata object is expected must not manufacture a
        // TypeMismatch (the real ERP shape: a scheduled-job/service reference into a platform call).
        assert!(is_assignable(&db, job, any_meta), "cold ref ≤ AnyMetadataRef");
        assert!(is_assignable(&db, job, cat_ref), "cold ref ≤ MetadataRef family");
        assert!(is_assignable(&db, roles, any_meta), "cold collection ≤ AnyMetadataRef");
        // Unknown-like on both sides: it never drives a mismatch, matching pre-Wave-1 behavior.
        assert!(is_assignable(&db, job, string), "cold ref stays soft (Unknown-like)");
        assert!(is_assignable(&db, cat_ref, job), "soft on the to-side too");
    }

    #[test]
    fn function_reflexive() {
        let db = InMemoryDb::new();
        let f = fn_ty(&db, vec![db.number(None, None), db.string(None, false)], db.boolean());
        assert!(is_assignable(&db, f, f));
    }

    #[test]
    fn common_module_coerces_to_platform_common_module() {
        use bsl_types::kind::ConfigId;
        let db = InMemoryDb::new();
        let specific = db.common_module("ИнтеграцияЕГАИСКлиент".to_string(), ConfigId::Root);
        let generic = db.platform_object("ОбщийМодуль".to_string());
        // a specific common module IS a `ОбщийМодуль` (Liskov), in both subtype and arg position
        assert!(is_assignable(&db, specific, generic));
        assert!(is_coercible_to(&db, specific, generic));
        // not the reverse — a generic `ОбщийМодуль` is not a specific module
        assert!(!is_assignable(&db, generic, specific));
    }

    #[test]
    fn a_selection_is_its_generic_platform_type() {
        let db = InMemoryDb::new();
        let selection =
            |parent, name| metadata_ref_id(&db, MetadataKind::Selection { parent }, name);
        let goods = selection(bsl_metadata::MdoType::Catalog, "Товары");
        for generic in ["СправочникВыборка", "CatalogSelection"] {
            let generic = db.platform_object(generic.to_string());
            assert!(is_assignable(&db, goods, generic));
            assert!(!is_assignable(
                &db,
                selection(bsl_metadata::MdoType::Document, "Заказ"),
                generic
            ));
        }
        let goods_ref = metadata_ref_id(&db, MetadataKind::CatalogRef, "Товары");
        assert!(!is_assignable(&db, goods, goods_ref), "a selection is not the reference");
    }

    #[test]
    fn function_arity_mismatch_is_rejected() {
        let db = InMemoryDb::new();
        let one = fn_ty(&db, vec![db.number(None, None)], db.boolean());
        let two = fn_ty(&db, vec![db.number(None, None), db.string(None, false)], db.boolean());
        assert!(!is_assignable(&db, one, two));
        assert!(!is_assignable(&db, two, one));
    }

    #[test]
    fn function_covariant_return_widens() {
        let db = InMemoryDb::new();
        let narrow = fn_ty(&db, vec![], db.number(None, None));
        let wide =
            fn_ty(&db, vec![], db.union(vec![db.number(None, None), db.string(None, false)]));
        assert!(
            is_assignable(&db, narrow, wide),
            "Number return ≤ Union return (covariant widening)"
        );
        assert!(
            !is_assignable(&db, wide, narrow),
            "Union return ≤ Number return must fail — String leg cannot satisfy Number callers"
        );
    }

    #[test]
    fn function_contravariant_param_widens() {
        let db = InMemoryDb::new();
        let wide_param = fn_ty(
            &db,
            vec![db.union(vec![db.number(None, None), db.string(None, false)])],
            db.boolean(),
        );
        let narrow_param = fn_ty(&db, vec![db.number(None, None)], db.boolean());
        assert!(
            is_assignable(&db, wide_param, narrow_param),
            "Fn(Union) ≤ Fn(Number) (contravariant — wider accepting subtype)"
        );
        assert!(
            !is_assignable(&db, narrow_param, wide_param),
            "Fn(Number) ≤ Fn(Union) must fail — String callers would slip through"
        );
    }

    #[test]
    fn function_mixed_variance() {
        let db = InMemoryDb::new();
        let from = fn_ty(
            &db,
            vec![db.union(vec![db.number(None, None), db.string(None, false)])],
            db.number(None, None),
        );
        let to = fn_ty(
            &db,
            vec![db.number(None, None)],
            db.union(vec![db.number(None, None), db.string(None, false)]),
        );
        assert!(is_assignable(&db, from, to));
        assert!(!is_assignable(&db, to, from));
    }

    #[test]
    fn tabular_row_metadata_ref_assignable_to_platform_object() {
        let db = InMemoryDb::new();
        let row = metadata_ref_id(
            &db,
            MetadataKind::TabularSectionRow { parent: bsl_metadata::MdoType::Catalog },
            "X.Y",
        );
        // Both the spaced platform spelling and the compact doc-comment spelling
        // (RU + EN) must bridge, so a parameter documented with either matches a
        // real tabular-section row value.
        for name in [
            "Строка табличной части",
            "Line of a tabular section",
            "СтрокаТабличнойЧасти",
            "TabularSectionRow",
            "ДанныеФормыЭлементКоллекции",
            "FormDataCollectionItem",
        ] {
            assert!(
                is_assignable(&db, row, db.platform_object(name.to_string())),
                "row must be assignable to {name:?}"
            );
        }
    }

    #[test]
    fn tabular_row_platform_object_assignable_to_metadata_ref() {
        let db = InMemoryDb::new();
        let row = metadata_ref_id(
            &db,
            MetadataKind::TabularSectionRow { parent: bsl_metadata::MdoType::Document },
            "X.Y",
        );
        for name in ["Строка табличной части", "ДанныеФормыЭлементКоллекции"]
        {
            let generic = db.platform_object(name.to_string());
            assert!(is_assignable(&db, generic, row), "{name:?} must be assignable to row");
        }
    }

    #[test]
    fn tabular_row_bridge_does_not_open_unrelated_platform_objects() {
        let db = InMemoryDb::new();
        let row = metadata_ref_id(
            &db,
            MetadataKind::TabularSectionRow { parent: bsl_metadata::MdoType::Catalog },
            "X.Y",
        );
        let unrelated = db.platform_object("ТаблицаЗначений".to_string());
        assert!(!is_assignable(&db, row, unrelated));
        assert!(!is_assignable(&db, unrelated, row));
    }

    #[test]
    fn coercible_anything_to_string() {
        let db = InMemoryDb::new();
        assert!(is_coercible_to(&db, db.number(None, None), db.string(None, false)));
        assert!(is_coercible_to(
            &db,
            db.date(bsl_types::facet::DateComponent::DateTime),
            db.string(None, false)
        ));
        assert!(is_coercible_to(&db, db.boolean(), db.string(None, false)));
        assert!(is_coercible_to(&db, db.null(), db.string(None, false)));
        assert!(is_coercible_to(&db, db.undefined(), db.string(None, false)));
        assert!(is_coercible_to(
            &db,
            db.union(vec![
                db.number(None, None),
                db.date(bsl_types::facet::DateComponent::DateTime)
            ]),
            db.string(None, false)
        ));
    }

    #[test]
    fn coercion_does_not_open_reverse_direction() {
        let db = InMemoryDb::new();
        assert!(!is_coercible_to(&db, db.string(None, false), db.number(None, None)));
        assert!(!is_coercible_to(
            &db,
            db.string(None, false),
            db.date(bsl_types::facet::DateComponent::DateTime)
        ));
        assert!(!is_coercible_to(&db, db.string(None, false), db.boolean()));
    }

    #[test]
    fn a_number_fits_a_boolean_slot_alone_or_as_a_union_member() {
        let db = InMemoryDb::new();
        let number = db.number(None, None);
        let date = db.date(bsl_types::facet::DateComponent::DateTime);
        let optional_boolean = db.union(vec![db.boolean(), db.undefined()]);
        assert!(is_coercible_to(&db, number, db.boolean()));
        assert!(is_coercible_to(&db, number, optional_boolean));
        assert!(!is_coercible_to(&db, date, optional_boolean));
        assert!(!is_coercible_to(&db, number, db.union(vec![date, db.undefined()])));
        assert!(!is_assignable(&db, number, db.boolean()));
    }

    #[test]
    fn coercion_does_not_leak_into_is_assignable() {
        let db = InMemoryDb::new();
        assert!(!is_assignable(&db, db.number(None, None), db.string(None, false)));
        assert!(!is_assignable(
            &db,
            db.date(bsl_types::facet::DateComponent::DateTime),
            db.string(None, false)
        ));
        assert!(!is_assignable(
            &db,
            db.union(vec![
                db.number(None, None),
                db.date(bsl_types::facet::DateComponent::DateTime)
            ]),
            db.string(None, false)
        ));
    }

    #[test]
    fn typed_array_assignable_to_unparameterised_array() {
        let db = InMemoryDb::new();
        let typed = db.array(Some(db.string(None, false)));
        assert!(is_assignable(&db, typed, db.array(None)));
    }

    #[test]
    fn unparameterised_array_assignable_to_typed_array_gradual() {
        let db = InMemoryDb::new();
        assert!(is_assignable(&db, db.array(None), db.array(Some(db.number(None, None)))));
    }

    #[test]
    fn typed_array_covariant_on_element() {
        let db = InMemoryDb::new();
        let narrow = db.array(Some(db.number(None, None)));
        let wide = db.array(Some(db.union(vec![db.number(None, None), db.string(None, false)])));
        assert!(is_assignable(&db, narrow, wide), "TypedArray covariant: Number ≤ Number|String");
        assert!(
            !is_assignable(&db, wide, narrow),
            "TypedArray covariant: Number|String ≰ Number — String leg cannot satisfy Number callers"
        );
    }

    #[test]
    fn typed_array_unrelated_elements_rejected() {
        let db = InMemoryDb::new();
        let str_arr = db.array(Some(db.string(None, false)));
        let num_arr = db.array(Some(db.number(None, None)));
        assert!(!is_assignable(&db, str_arr, num_arr));
        assert!(!is_assignable(&db, num_arr, str_arr));
    }

    #[test]
    fn typed_array_reflexivity_holds() {
        let db = InMemoryDb::new();
        let ta = db.array(Some(db.string(None, false)));
        assert!(is_assignable(&db, ta, ta));
    }

    #[test]
    fn typed_array_bridge_does_not_open_unrelated_ty_pairs() {
        let db = InMemoryDb::new();
        assert!(!is_assignable(&db, db.string(None, false), db.array(None)));
        assert!(!is_assignable(&db, db.array(None), db.string(None, false)));
        assert!(!is_assignable(&db, db.number(None, None), db.array(Some(db.number(None, None)))));
    }

    #[test]
    fn function_unknown_short_circuit_wins_over_variance() {
        let db = InMemoryDb::new();
        let f = fn_ty(&db, vec![db.number(None, None)], db.boolean());
        assert!(is_assignable(&db, db.unknown(), f));
        assert!(is_assignable(&db, f, db.unknown()));
    }

    #[test]
    fn null_assignable_to_ref_types() {
        let db = InMemoryDb::new();
        let cat_ref = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        assert!(is_assignable(&db, db.null(), cat_ref));
        assert!(!is_assignable(&db, db.null(), db.number(None, None)));
    }

    #[test]
    fn any_is_universal_both_directions() {
        let db = InMemoryDb::new();
        let any = db.any();
        let number = db.number(None, None);
        assert!(is_assignable(&db, number, any), "A ≤ Any (universal top)");
        assert!(is_assignable(&db, any, number), "Any ≤ A (universal, gradual)");
    }

    #[test]
    fn concrete_ref_assignable_to_any_ref() {
        let db = InMemoryDb::new();
        let cat = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        let doc = metadata_ref_id(&db, MetadataKind::DocumentRef, "ПКО");
        assert!(is_assignable(&db, cat, db.any_ref()));
        assert!(is_assignable(&db, doc, db.any_ref()));
    }

    #[test]
    fn any_metadata_ref_assignable_to_any_ref() {
        let db = InMemoryDb::new();
        assert!(is_assignable(
            &db,
            db.any_metadata_ref(bsl_metadata::MdoType::Catalog),
            db.any_ref()
        ));
    }

    #[test]
    fn any_ref_not_assignable_to_concrete_ref() {
        let db = InMemoryDb::new();
        let cat = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        assert!(!is_assignable(&db, db.any_ref(), cat));
        assert!(!is_assignable(
            &db,
            db.any_ref(),
            db.any_metadata_ref(bsl_metadata::MdoType::Catalog)
        ));
    }

    #[test]
    fn concrete_ref_assignable_to_matching_flavour() {
        let db = InMemoryDb::new();
        let cat = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        let doc = metadata_ref_id(&db, MetadataKind::DocumentRef, "ПКО");
        let any_catalog = db.any_metadata_ref(bsl_metadata::MdoType::Catalog);
        assert!(is_assignable(&db, cat, any_catalog), "CatalogRef ≤ AnyMetadataRef{{Catalog}}");
        assert!(
            !is_assignable(&db, doc, any_catalog),
            "DocumentRef ≰ AnyMetadataRef{{Catalog}} — wrong flavour"
        );
    }

    #[test]
    fn any_metadata_ref_not_assignable_to_concrete_ref() {
        let db = InMemoryDb::new();
        let cat = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        let any_catalog = db.any_metadata_ref(bsl_metadata::MdoType::Catalog);
        assert!(!is_assignable(&db, any_catalog, cat));
    }

    #[test]
    fn null_assignable_to_any_ref() {
        let db = InMemoryDb::new();
        assert!(is_assignable(&db, db.null(), db.any_ref()));
        assert!(is_assignable(&db, db.null(), db.any_metadata_ref(bsl_metadata::MdoType::Catalog)));
    }

    #[test]
    fn number_not_assignable_to_any_ref() {
        let db = InMemoryDb::new();
        assert!(!is_assignable(&db, db.number(None, None), db.any_ref()));
        assert!(!is_assignable(&db, db.string(None, false), db.any_ref()));
    }

    #[test]
    fn register_record_keys_not_assignable_to_any_ref() {
        let db = InMemoryDb::new();
        for kind in [
            MetadataKind::InformationRegisterRef,
            MetadataKind::AccumulationRegisterRef,
            MetadataKind::AccountingRegisterRef,
            MetadataKind::CalculationRegisterRef,
        ] {
            let key = metadata_ref_id(&db, kind, "Регистр1");
            assert!(!is_assignable(&db, key, db.any_ref()), "{kind:?} is a record key, not a ref");
        }
        assert!(!is_assignable(
            &db,
            db.any_metadata_ref(bsl_metadata::MdoType::InformationRegister),
            db.any_ref()
        ));
        let enum_ref = metadata_ref_id(&db, MetadataKind::EnumRef, "ВидыОпераций");
        assert!(is_assignable(&db, enum_ref, db.any_ref()));
    }

    #[test]
    fn union_arg_coercible_when_a_regular_member_fits() {
        let db = InMemoryDb::new();
        let spreadsheet = db.platform_object("ТабличныйДокумент".to_string());
        let binary = db.platform_object("ДвоичныеДанные".to_string());
        let from = db.union(vec![binary, spreadsheet]);
        assert!(
            is_coercible_to(&db, from, spreadsheet),
            "a union argument with a fitting regular member is an over-approximation, not a bug"
        );
        assert!(
            !is_assignable(&db, from, spreadsheet),
            "the lattice keeps the sound all-members rule for unions"
        );
    }

    #[test]
    fn union_arg_with_binary_alternative_accepted_for_same_shape() {
        // The complementary positive to the rejection below: the SAME fitting
        // arm (ТаблицаЗначений), but the alternative is the binary payload —
        // the template-ambiguity carve-out applies and the call passes.
        let db = InMemoryDb::new();
        let table = db.value_table(None, bsl_types::facet::TableSource::Unknown);
        let binary = db.platform_object("ДвоичныеДанные".to_string());
        let from = db.union(vec![table, binary]);
        assert!(is_coercible_to(&db, from, table));
    }

    #[test]
    fn union_arg_with_non_binary_alternative_rejected() {
        // A dynamic РезультатЗапроса.Выгрузить yields ТаблицаЗначений |
        // ДеревоЗначений; loading the tree arm into a flat ТаблицаЗначений
        // slot is a genuine error and must keep firing — the existential
        // acceptance is reserved for the binary-payload template ambiguity.
        let db = InMemoryDb::new();
        let table = db.value_table(None, bsl_types::facet::TableSource::Unknown);
        let tree = db.platform_object("ДеревоЗначений".to_string());
        let from = db.union(vec![table, tree]);
        assert!(!is_coercible_to(&db, from, table));
    }

    #[test]
    fn union_arg_with_undefined_flag_member_rejected() {
        let db = InMemoryDb::new();
        let structure = db.structure(None);
        let from = db.union(vec![structure, db.undefined()]);
        assert!(
            !is_coercible_to(&db, from, structure),
            "a maybe-absent value into a slot that does not admit absence must keep firing"
        );
    }

    #[test]
    fn documented_union_fits_where_one_member_fits() {
        let db = InMemoryDb::new();
        let structure = db.structure(None);
        let number = db.number(None, None);
        let maybe_structure = db.union(vec![structure, db.undefined()]);
        assert!(is_coercible_documented_union(&db, maybe_structure, structure));
        assert!(!is_coercible_to(&db, maybe_structure, structure));
        assert!(!is_assignable(&db, maybe_structure, structure));

        let maybe_number = db.union(vec![number, db.undefined()]);
        assert!(!is_coercible_documented_union(&db, maybe_number, structure));
        assert!(!is_coercible_documented_union(&db, number, structure));
    }

    #[test]
    fn union_arg_with_null_flag_into_ref_passes() {
        let db = InMemoryDb::new();
        let cat = metadata_ref_id(&db, MetadataKind::CatalogRef, "Контрагенты");
        let from = db.union(vec![cat, db.null()]);
        assert!(
            is_coercible_to(&db, from, cat),
            "Null flows into ref slots by the null-to-ref rule, so the flag member fits"
        );
    }

    #[test]
    fn union_arg_without_fitting_regular_member_rejected() {
        let db = InMemoryDb::new();
        let from = db.union(vec![db.number(None, None), db.boolean()]);
        let to = db.date(bsl_types::facet::DateComponent::DateTime);
        assert!(!is_coercible_to(&db, from, to));
    }

    #[test]
    fn spreadsheet_document_assignable_to_area_param_one_way() {
        let db = InMemoryDb::new();
        let spreadsheet = db.platform_object("ТабличныйДокумент".to_string());
        let area = db.platform_object("ОбластьЯчеекТабличногоДокумента".to_string());
        let area_en = db.platform_object("SpreadsheetDocumentRange".to_string());
        assert!(is_assignable(&db, spreadsheet, area));
        assert!(is_assignable(&db, spreadsheet, area_en));
        assert!(
            !is_assignable(&db, area, spreadsheet),
            "an area value must not be admitted where a full spreadsheet document is required"
        );
        let unrelated = db.platform_object("ТаблицаЗначений".to_string());
        assert!(!is_assignable(&db, spreadsheet, unrelated));
        assert!(!is_assignable(&db, unrelated, area));
    }

    #[test]
    fn concrete_manager_assignable_to_generic_manager_one_way() {
        let db = InMemoryDb::new();
        let manager = db.object_manager(
            bsl_metadata::MdoType::Document,
            "ПКО".to_string(),
            &bsl_types::testing::RootConfigCtx,
        );
        let generic_ru = db.platform_object("ДокументМенеджер".to_string());
        let generic_en = db.platform_object("DocumentManager".to_string());
        assert!(is_assignable(&db, manager, generic_ru));
        assert!(is_assignable(&db, manager, generic_en));
        assert!(
            !is_assignable(&db, generic_ru, manager),
            "a generic manager must not be admitted where a concrete one is required"
        );
        let wrong_kind = db.platform_object("СправочникМенеджер".to_string());
        assert!(
            !is_assignable(&db, manager, wrong_kind),
            "a document manager is not a catalog manager"
        );
    }

    #[test]
    fn this_object_assignable_to_generic_object_name() {
        let db = InMemoryDb::new();
        let owner = bsl_types::facet::MdoRefFacet::new(
            bsl_metadata::MdoType::Document,
            "ЗаказДавальца".to_string(),
        );
        let this_object = db.mk_this_object(bsl_types::kind::ConfigId::Root, owner.clone());
        let generic = db.platform_object("ДокументОбъект".to_string());
        assert!(is_assignable(&db, this_object, generic));
        let wrong = db.platform_object("СправочникОбъект".to_string());
        assert!(!is_assignable(&db, this_object, wrong));

        let this_manager = db.mk_this_manager(bsl_types::kind::ConfigId::Root, owner);
        let generic_manager = db.platform_object("ДокументМенеджер".to_string());
        assert!(is_assignable(&db, this_manager, generic_manager));
    }

    #[test]
    fn constant_value_manager_assignable_to_its_generic_name() {
        let db = InMemoryDb::new();
        let value_manager = metadata_ref_id(&db, MetadataKind::ConstantValueManager, "СтрокаКонст");
        let generic = db.platform_object("КонстантаМенеджерЗначения".to_string());
        assert!(is_assignable(&db, value_manager, generic));
        assert!(!is_assignable(
            &db,
            value_manager,
            db.platform_object("СправочникОбъект".to_string())
        ));
        assert!(!is_assignable(
            &db,
            db.platform_object("КонстантаМенеджерЗначения".to_string()),
            value_manager
        ));
    }

    #[test]
    fn tabular_section_assignable_to_generic_tabular_section() {
        let db = InMemoryDb::new();
        let ts = metadata_ref_id(
            &db,
            MetadataKind::TabularSection { parent: bsl_metadata::MdoType::Document },
            "ЗаказДавальца.Товары",
        );
        assert!(is_assignable(&db, ts, db.platform_object("ТабличнаяЧасть".to_string())));
        assert!(!is_assignable(&db, ts, db.platform_object("СправочникОбъект".to_string())));
    }

    #[test]
    fn typed_form_data_assignable_to_generic_form_data_name() {
        let db = InMemoryDb::new();
        let owner = bsl_types::facet::MdoRefFacet::new(
            bsl_metadata::MdoType::Document,
            "Анкета".to_string(),
        );
        let typed = db.mk_form_data(bsl_types::facet::FormDataFacet::Structure, Some(owner));
        let generic = db.platform_object("ДанныеФормыСтруктура".to_string());
        assert!(is_assignable(&db, typed, generic));
        let other = db.platform_object("ДанныеФормыКоллекция".to_string());
        assert!(
            !is_assignable(&db, typed, other),
            "a structure is not a collection — only the matching generic name widens"
        );
    }

    #[test]
    fn managed_form_admits_its_deprecated_synonym_name() {
        let db = InMemoryDb::new();
        let form = db.platform_object("ФормаКлиентскогоПриложения".to_string());
        for synonym in ["УправляемаяФорма", "управляемаяформа", "ManagedForm"]
        {
            assert!(
                is_assignable(&db, form, db.platform_object(synonym.to_string())),
                "ФормаКлиентскогоПриложения must satisfy its deprecated synonym {synonym:?}"
            );
        }
        assert!(
            !is_assignable(&db, db.platform_object("УправляемаяФорма".to_string()), form),
            "one direction only"
        );
        // `Форма` is the legacy ordinary-form type with its own API, NOT a
        // supertype the managed form satisfies — must keep firing.
        assert!(!is_assignable(&db, form, db.platform_object("Форма".to_string())));
        assert!(!is_assignable(&db, form, db.platform_object("Form".to_string())));
        assert!(
            !is_assignable(&db, form, db.platform_object("Структура".to_string())),
            "the bridge must not open unrelated platform objects"
        );
    }

    #[test]
    fn type_sets_overlap_recognises_platform_variants_only_in_the_subtype_direction() {
        let db = InMemoryDb::new();
        let object = |name: &str| db.platform_object(name.to_string());
        let stream = object("Поток");
        let memory_stream_or_undef = db.union(vec![object("ПотокВПамяти"), db.undefined()]);
        assert!(type_sets_overlap(&db, stream, memory_stream_or_undef));
        assert!(!type_sets_overlap(&db, object("ПотокВПамяти"), stream));
        assert!(!type_sets_overlap(&db, object("ЗаписьXML"), object("ОбъектЗаписиXML")));
        assert!(!type_sets_overlap(&db, object("УзелDOM"), object("УзелHTML")));
    }

    #[test]
    fn a_reference_to_an_infobase_object_lowers_to_any_ref() {
        use bsl_metadata::MdoType;
        let db = InMemoryDb::new();
        for spelling in ["СсылкаНаОбъектИнформационнойБазы", "ReferenceToObjectOfInformationBase"]
        {
            let any = crate::lower::builtin_names::bare_name_to_typeid(&db, spelling);
            assert_eq!(any, db.any_ref(), "{spelling}");
            assert!(is_ref_ty(&db, any));
            assert!(is_assignable(&db, db.null(), any));
            assert!(is_assignable(&db, db.any_metadata_ref(MdoType::Document), any));
            assert!(!is_assignable(&db, any, db.any_metadata_ref(MdoType::Document)));
            assert!(!is_assignable(&db, db.any_metadata_ref(MdoType::InformationRegister), any));
        }
    }

    #[test]
    fn a_variant_fits_its_broader_platform_type() {
        let db = InMemoryDb::new();
        let object = |name: &str| db.platform_object(name.to_string());
        let reader = object("ОбъектЧтенияXML");
        assert!(is_assignable(&db, object("ЧтениеXML"), reader));
        assert!(!is_assignable(&db, object("ЗаписьXML"), reader));
        assert!(!is_coercible_to(&db, object("ЗаписьXML"), reader));

        let node = object("УзелHTML");
        let attribute = object("АтрибутHTML");
        assert!(
            is_coercible_to(&db, node, attribute),
            "a node read from the document may be the attribute the slot names"
        );
        assert!(!is_assignable(&db, node, attribute), "the lattice keeps the broader type wider");
        assert!(!is_coercible_to(&db, object("ТекстHTML"), attribute));

        assert!(!is_assignable(&db, node, object("УзелDOM")));
        assert!(!is_coercible_to(&db, object("УзелDOM"), node));
        assert!(!is_coercible_to(&db, object("УзелDOM"), object("ЭлементЯкорьHTML")));

        let in_memory = object("ПотокВПамяти");
        assert!(is_assignable(&db, in_memory, object("Поток")));
        assert!(!is_coercible_to(&db, object("Поток"), in_memory), "a plain stream exists");

        let xml_writer = object("ЗаписьXML");
        assert!(is_assignable(&db, xml_writer, object("ОбъектЗаписиXML")));
        assert!(
            !is_coercible_to(&db, object("ОбъектЗаписиXML"), xml_writer),
            "a plain XMLRecordObject exists via constructor"
        );
    }

    #[test]
    fn a_form_item_choice_is_made_of_items_and_one_of_them_fits() {
        use bsl_types::facet::FormElementFacet as K;
        let db = InMemoryDb::new();
        let object = |name: &str| db.platform_object(name.to_string());
        let all_five = [
            object("ДекорацияФормы"),
            object("ГруппаФормы"),
            object("КнопкаФормы"),
            object("ТаблицаФормы"),
            object("ПолеФормы"),
        ];
        let found = db.union(all_five.to_vec());
        assert!(is_form_item_choice(&db, found, object("ГруппаФормы")));
        assert!(!is_form_item_choice(&db, found, db.number(None, None)));
        let mut unset_parts = all_five.to_vec();
        unset_parts.push(db.undefined());
        let unset = db.union(unset_parts);
        assert!(!is_form_item_choice(&db, unset, object("ГруппаФормы")));
        let optional = db.union(vec![object("ГруппаФормы"), db.undefined()]);
        assert!(is_form_item_choice(&db, unset, optional));
        assert!(!is_form_item_choice(
            &db,
            db.union(vec![object("ДекорацияФормы"), db.undefined()]),
            optional
        ));
        assert!(!is_form_item_choice(&db, object("ДекорацияФормы"), object("ГруппаФормы")));
        // Narrow branch unions of concrete kinds (literal Тип("…") or XML controls) keep full-type checking.
        let narrow_branch = db.union(vec![object("ПолеФормы"), object("ДекорацияФормы")]);
        assert!(!is_form_item_choice(
            &db,
            narrow_branch,
            db.union(vec![object("ПолеФормы"), db.undefined()])
        ));
        let concrete_branch = db.union(vec![
            db.mk_form_control(K::Field, None),
            db.mk_form_control(K::Decoration, None),
        ]);
        assert!(!is_form_item_choice(
            &db,
            concrete_branch,
            db.union(vec![object("ПолеФормы"), db.undefined()])
        ));
    }

    #[test]
    fn all_form_items_is_not_widened_to_form_items_collection() {
        let db = InMemoryDb::new();
        // ВсеЭлементыФормы and ЭлементыФормы are NOT in a subtype relation: the
        // latter has Получить/Индекс that the former lacks, so the bridge must
        // not admit one for the other in either direction.
        let all = db.platform_object("ВсеЭлементыФормы".to_string());
        let items = db.platform_object("ЭлементыФормы".to_string());
        assert!(!is_assignable(&db, all, items));
        assert!(!is_assignable(&db, items, all));
    }

    /// Корпусные имена сводит к канону интернирование, а внекорпусному номиналу
    /// канона взять неоткуда — регистр ему складывает уже присваиваемость.
    #[test]
    fn uncorpused_nominal_names_fold_case() {
        let db = InMemoryDb::new();
        for (a, b) in
            [("ДокументМенеджер", "документменеджер"), ("УправляемаяФорма", "УПРАВЛЯЕМАЯФОРМА")]
        {
            let left = db.platform_object(a.to_string());
            let right = db.platform_object(b.to_string());
            assert!(is_assignable(&db, left, right), "{a} и {b} — одно имя");
            assert!(is_assignable(&db, right, left), "и в обратную сторону");
        }
        let unrelated = db.platform_object("ДокументМенеджер".to_string());
        let other = db.platform_object("СправочникМенеджер".to_string());
        assert!(!is_assignable(&db, unrelated, other), "разные имена совместимыми не становятся");
    }

    #[test]
    fn generic_bridge_is_cyrillic_case_insensitive() {
        let db = InMemoryDb::new();
        let manager = db.object_manager(
            bsl_metadata::MdoType::Document,
            "ПКО".to_string(),
            &bsl_types::testing::RootConfigCtx,
        );
        let lowercase = db.platform_object("документМенеджер".to_string());
        assert!(
            is_assignable(&db, manager, lowercase),
            "BSL identifiers are case-insensitive, Cyrillic included"
        );
    }

    #[test]
    fn this_object_coercible_to_any_ref_only_for_documented_ref_bearing_objects() {
        let db = InMemoryDb::new();
        let owner = bsl_types::facet::MdoRefFacet::new(
            bsl_metadata::MdoType::Document,
            "ЗаказДавальца".to_string(),
        );
        let this_object = db.mk_this_object(bsl_types::kind::ConfigId::Root, owner.clone());
        let doc_ref = metadata_ref_id(&db, MetadataKind::DocumentRef, "ЗаказДавальца");
        let joined = db.union(vec![this_object, doc_ref]);
        assert!(
            is_coercible_to_for_signature(&db, this_object, db.any_ref(), true),
            "СообщитьПользователю(..., ЭтотОбъект, ...) is the canonical БСП call"
        );
        assert!(
            is_coercible_to_for_signature(&db, joined, db.any_ref(), true),
            "an inferred union of ЭтотОбъект and Ссылка keeps the doc-comment coercion"
        );
        assert!(
            !is_coercible_to(&db, this_object, db.any_ref()),
            "platform signatures like Новый МоментВремени require a real ref"
        );
        assert!(
            !is_coercible_to_for_signature(&db, joined, db.any_ref(), false),
            "platform signatures reject ЭтотОбъект inside a union as well"
        );
        assert!(
            !is_assignable(&db, this_object, db.any_ref()),
            "in the lattice an object stays distinct from a ref"
        );
        let dp_owner = bsl_types::facet::MdoRefFacet::new(
            bsl_metadata::MdoType::DataProcessor,
            "ТестоваяОбработка".to_string(),
        );
        let dp_this_object = db.mk_this_object(bsl_types::kind::ConfigId::Root, dp_owner);
        assert!(
            !is_coercible_to_for_signature(&db, dp_this_object, db.any_ref(), true),
            "a data processor has no reference type"
        );
        let this_manager = db.mk_this_manager(bsl_types::kind::ConfigId::Root, owner);
        assert!(
            !is_coercible_to_for_signature(&db, this_manager, db.any_ref(), true),
            "a manager is not a ref under any policy"
        );
    }

    #[test]
    fn never_is_bottom() {
        let db = InMemoryDb::new();
        let never = db.never();
        let number = db.number(None, None);
        assert!(is_assignable(&db, never, number), "Never ≤ A (bottom)");
        assert!(!is_assignable(&db, number, never), "A ≤ Never must fail (not reflexive)");
        assert!(is_assignable(&db, never, never), "Never ≤ Never (reflexive)");
    }

    fn projected_value_table(db: &dyn TypeKernelDb, col: &str) -> TypeId {
        use bsl_types::facet::TableSource;
        use bsl_types::kind::{
            Projection, ProjectionField, ProjectionFieldSource, ProjectionOrigin,
        };
        let proj = Arc::new(Projection::new(
            Arc::from([ProjectionField::new(
                col.to_string(),
                db.string(None, false),
                ProjectionFieldSource::Column,
            )]),
            ProjectionOrigin::SdblQuery,
            None,
        ));
        db.value_table(Some(proj), TableSource::SdblUnload)
    }

    #[test]
    fn value_table_projection_coerces_to_bare_union_member() {
        use bsl_types::facet::TableSource;
        let db = InMemoryDb::new();

        // `Запрос.Выполнить().Выгрузить()` — a projected ValueTable.
        let arg = projected_value_table(&db, "ШтрихкодУпаковки");
        // A callee documents the slot as `Неопределено | ТаблицаЗначений`: the
        // ValueTable member is bare (no projection).
        let bare = db.value_table(None, TableSource::Unknown);
        let param = db.union(vec![db.undefined(), bare]);

        assert!(
            is_coercible_to(&db, arg, param),
            "a projected ValueTable must satisfy a bare ТаблицаЗначений union member"
        );
        assert!(
            is_assignable(&db, arg, bare),
            "the union .any() path relies on direct assignability"
        );
    }

    #[test]
    fn tabular_section_coercible_to_bare_value_table_argument_only() {
        use bsl_types::facet::TableSource;
        let db = InMemoryDb::new();
        // `ЗаполнитьДатыОтгрузкиВТаблице(Дата, Объект.Продукция, …)` — the helper
        // documents the slot as the bare `ТаблицаЗначений`.
        let ts = metadata_ref_id(
            &db,
            MetadataKind::TabularSection { parent: bsl_metadata::MdoType::Document },
            "ЗаказДавальца.Продукция",
        );
        let value_table = db.value_table(None, TableSource::Unknown);
        assert!(
            is_coercible_to(&db, ts, value_table),
            "a tabular section satisfies a ТаблицаЗначений slot at the call boundary"
        );
        // A documented union slot `ТаблицаЗначений, РезультатЗапроса, Массив`
        // still admits the tabular section through its bare ValueTable member.
        let union_slot = db.union(vec![
            value_table,
            db.platform_object("РезультатЗапроса".to_string()),
            db.array(None),
        ]);
        assert!(is_coercible_to(&db, ts, union_slot), "the bare ВТ union member admits it");

        assert!(
            !is_assignable(&db, ts, value_table),
            "in the lattice a tabular section stays distinct from a ValueTable"
        );
        assert!(
            !is_coercible_to(&db, value_table, ts),
            "one direction only — a real ТаблицаЗначений is not a concrete tabular section"
        );
        // A column-shaped (projected) target is an inferred slot, not a doc
        // type; the tabular section is not proven to carry those columns.
        let projected = projected_value_table(&db, "Номенклатура");
        assert!(
            !is_coercible_to(&db, ts, projected),
            "a projected ValueTable target is not admitted without proven column shape"
        );
    }

    #[test]
    fn form_table_control_assignable_to_generic_form_table_one_way() {
        use bsl_types::facet::FormElementFacet;
        let db = InMemoryDb::new();
        // `Элементы.Список` is a form table control passed into a parameter
        // documented `ТаблицаФормы` (a union member in the БСП command helper).
        let control = db.mk_form_control(FormElementFacet::Table, None);
        let generic_ru = db.platform_object("ТаблицаФормы".to_string());
        let generic_en = db.platform_object("FormTable".to_string());
        assert!(is_assignable(&db, control, generic_ru));
        assert!(is_assignable(&db, control, generic_en));
        assert!(
            !is_assignable(&db, generic_ru, control),
            "a generic ТаблицаФормы must not be admitted where a concrete control is required"
        );
        let wrong = db.platform_object("ПолеФормы".to_string());
        assert!(
            !is_assignable(&db, control, wrong),
            "a table control is not a ПолеФормы — only the matching generic name widens"
        );
        let field = db.mk_form_control(FormElementFacet::Field, None);
        assert!(is_assignable(&db, field, db.platform_object("ПолеФормы".to_string())));
    }

    #[test]
    fn form_item_union_argument_is_accepted_when_one_kind_fits() {
        let db = InMemoryDb::new();
        let item = |name: &str| db.platform_object(name.to_string());
        let created = db.union(vec![
            item("ДекорацияФормы"),
            item("ГруппаФормы"),
            item("КнопкаФормы"),
            item("ТаблицаФормы"),
            item("ПолеФормы"),
        ]);
        let parent_slot = db.union(vec![
            item("ГруппаФормы"),
            item("ТаблицаФормы"),
            item("ФормаКлиентскогоПриложения"),
        ]);
        assert!(
            is_coercible_to(&db, created, parent_slot),
            "the kind chosen by a non-literal Тип argument may be a group"
        );
        assert!(
            !is_assignable(&db, created, parent_slot),
            "the lattice keeps the all-members rule"
        );
        assert!(
            !is_coercible_to(&db, item("ПолеФормы"), parent_slot),
            "a narrowed field still cannot be a parent"
        );
        let mixed = db.union(vec![item("ГруппаФормы"), db.number(None, None)]);
        assert!(
            !is_coercible_to(&db, mixed, item("ГруппаФормы")),
            "only a union made of form items gets the latitude"
        );
        let maybe_absent = db.union(vec![item("ГруппаФормы"), item("ПолеФормы"), db.undefined()]);
        assert!(
            !is_coercible_to(&db, maybe_absent, parent_slot),
            "a possibly absent item still fails a slot that does not admit Неопределено"
        );
    }

    #[test]
    fn form_item_of_unknown_kind_is_accepted_where_some_item_kind_is() {
        use bsl_types::facet::FormElementFacet as K;
        let db = InMemoryDb::new();
        let item = |name: &str| db.platform_object(name.to_string());
        let parent_slot = db.union(vec![
            item("ГруппаФормы"),
            item("ТаблицаФормы"),
            item("ФормаКлиентскогоПриложения"),
        ]);
        for unknown in
            [db.mk_form_control(K::Other, None), item("ЭлементФормы"), item("FormControl")]
        {
            assert!(is_coercible_to(&db, unknown, parent_slot), "{:?}", db.lookup_type(unknown));
            assert!(is_coercible_to(&db, unknown, item("ДекорацияФормы")));
            for base in [item("ЭлементФормы"), item("FormControl")] {
                assert!(is_coercible_to(&db, unknown, base));
                let optional_base = db.union(vec![base, db.undefined()]);
                assert!(is_coercible_to(&db, unknown, optional_base));
            }
            assert!(
                !is_assignable(&db, unknown, parent_slot),
                "the lattice keeps the base type wider than each kind"
            );
            assert!(
                !is_coercible_to(&db, unknown, db.number(None, None)),
                "a slot that admits no item still reports it"
            );
            assert!(!is_coercible_to(&db, unknown, item("ТаблицаЗначений")));
        }
        assert!(
            !is_coercible_to(&db, db.string(None, false), parent_slot),
            "a string is no item of any kind"
        );
        assert!(
            !is_coercible_to(&db, db.mk_form_control(K::Field, None), parent_slot),
            "a field of known kind still cannot be a parent"
        );
    }

    #[test]
    fn form_group_family_all_widen_to_generic_form_group() {
        use bsl_types::facet::FormElementFacet as K;
        let db = InMemoryDb::new();
        let group_ru = db.platform_object("ГруппаФормы".to_string());
        let group_en = db.platform_object("FormGroup".to_string());
        for kind in [K::Group, K::UsualGroup, K::Pages, K::Page, K::CommandBar, K::ButtonGroup] {
            let control = db.mk_form_control(kind, None);
            assert!(is_assignable(&db, control, group_ru), "{kind:?} widens to ГруппаФормы");
            assert!(is_assignable(&db, control, group_en), "{kind:?} widens to FormGroup");
            assert!(
                !is_assignable(&db, control, db.platform_object("ТаблицаФормы".to_string())),
                "{kind:?} is a group, not a ТаблицаФормы"
            );
        }
        // An untyped `Other` control widens to nothing.
        let other = db.mk_form_control(K::Other, None);
        assert!(!is_assignable(&db, other, group_ru));
    }

    #[test]
    fn value_table_distinct_projections_stay_distinct_but_bridge_the_bare_type() {
        use bsl_types::facet::TableSource;
        let db = InMemoryDb::new();
        let a = projected_value_table(&db, "A");
        let b = projected_value_table(&db, "B");
        let bare = db.value_table(None, TableSource::Unknown);

        // Two fully-projected, differently-shaped tables remain distinguishable.
        assert!(!is_assignable(&db, a, b));
        // Either is interchangeable with the bare type, both directions.
        assert!(is_assignable(&db, a, bare));
        assert!(is_assignable(&db, bare, a));
    }

    #[test]
    fn colon_qualified_platform_phantom_is_assignable_to_its_generic() {
        // `Метаданные.НайтиПоТипу` returns a union of `ОбъектМетаданных: <variant>` phantoms;
        // each IS an `ОбъектМетаданных` (the bare name a doc comment annotates), but not the
        // reverse, and not a different generic.
        let db = InMemoryDb::new();
        let specific = db.platform_object("ОбъектМетаданных: HTTPСервис".to_string());
        let generic = db.platform_object("ОбъектМетаданных".to_string());
        assert!(is_assignable(&db, specific, generic), "specific variant IS the generic");
        assert!(!is_assignable(&db, generic, specific), "generic is NOT a specific variant");
        assert!(
            !is_assignable(
                &db,
                specific,
                db.platform_object("ОбъектМетаданныхСправочник".to_string())
            ),
            "the colon prefix must match the generic exactly, not merely share a stem"
        );
    }

    // ---- keyed maps -----------------------------------------------------------------------

    fn keyed_map(db: &dyn TypeKernelDb) -> TypeId {
        use bsl_types::kind::{
            Projection, ProjectionField, ProjectionFieldSource, ProjectionOrigin,
        };
        let field = ProjectionField::new(
            "сумма".to_string(),
            db.number(None, None),
            ProjectionFieldSource::DocComment,
        );
        db.map_keyed(Arc::new(Projection::new(
            vec![field].into(),
            ProjectionOrigin::DocComment,
            None,
        )))
    }

    #[test]
    fn a_keyed_map_and_a_plain_map_fit_each_other() {
        let db = InMemoryDb::new();
        let keyed = keyed_map(&db);
        let plain = db.map(None, None);
        assert!(is_assignable(&db, keyed, plain), "keyed into plain");
        assert!(is_assignable(&db, plain, keyed), "plain into keyed");
        assert!(is_assignable(&db, keyed, keyed));
    }

    #[test]
    fn keyed_maps_are_compared_by_their_key_and_value_types_exactly_as_plain_ones() {
        // The comparison erases the entries and nothing else: a keyed map has no key or value
        // type, so it answers what an untyped plain map answers — "yes" to an untyped map and
        // "no" to a typed one, and the same from the other side. Both answers occur, so a rule
        // that says "yes" whenever entries are present cannot pass.
        let db = InMemoryDb::new();
        let string = db.string(None, false);
        let number = db.number(None, None);
        let by_text = db.map(Some(string), Some(number));
        let by_number = db.map(Some(number), Some(string));
        let untyped = db.map(None, None);
        let keyed = keyed_map(&db);

        assert!(is_assignable(&db, untyped, untyped));
        assert!(!is_assignable(&db, untyped, by_text));
        assert!(!is_assignable(&db, by_text, untyped));

        assert!(is_assignable(&db, keyed, untyped), "keyed -> untyped, like untyped -> untyped");
        assert!(is_assignable(&db, untyped, keyed), "untyped -> keyed");
        for typed in [by_text, by_number] {
            assert!(!is_assignable(&db, keyed, typed), "keyed -> typed, like untyped -> typed");
            assert!(!is_assignable(&db, typed, keyed), "typed -> keyed, like typed -> untyped");
        }
    }

    #[test]
    fn a_keyed_map_does_not_fit_what_a_plain_map_does_not_fit() {
        let db = InMemoryDb::new();
        let keyed = keyed_map(&db);
        let string = db.string(None, false);
        let typed = db.map(Some(string), Some(db.number(None, None)));
        let number = db.number(None, None);
        assert_eq!(
            is_assignable(&db, keyed, number),
            is_assignable(&db, db.map(None, None), number)
        );
        assert!(!is_assignable(&db, keyed, number));
        assert!(!is_assignable(&db, number, keyed));
        assert_eq!(is_assignable(&db, typed, keyed), is_assignable(&db, typed, db.map(None, None)),);
    }

    #[test]
    fn a_keyed_map_does_not_fit_a_structure_and_a_structure_does_not_fit_it() {
        let db = InMemoryDb::new();
        let keyed = keyed_map(&db);
        let structure = db.structure(None);
        assert_eq!(
            is_assignable(&db, keyed, structure),
            is_assignable(&db, db.map(None, None), structure)
        );
        assert_eq!(
            is_assignable(&db, structure, keyed),
            is_assignable(&db, structure, db.map(None, None))
        );
    }

    #[test]
    fn a_description_remembering_its_object_is_the_platform_description() {
        // The remembered object refines the value, not the platform type: it is assignable
        // to and from the bare description, and a description of another object still
        // differs from it only by what it remembers.
        use bsl_metadata::MdoType;
        use bsl_types::facet::{DescribedObject, DescribedPart};

        let db = InMemoryDb::new();
        let name = "ОбъектМетаданных: Справочник".to_string();
        let bare = db.platform_object(name.clone());
        let described = |object: &str| {
            db.described_platform_object(
                name.clone(),
                DescribedObject::new(
                    MdoType::Catalog,
                    object.to_string(),
                    DescribedPart::Description,
                ),
            )
        };
        let goods = described("Товары");
        let partners = described("Контрагенты");
        assert_ne!(goods, bare);
        assert_ne!(goods, partners);
        assert!(is_assignable(&db, goods, bare));
        assert!(is_assignable(&db, bare, goods));
        assert!(is_assignable(&db, goods, partners));
    }

    #[test]
    fn type_algebra_union_is_commutative_and_unknown_monotonic() {
        let db = InMemoryDb::new();
        let catalog_ref = db.metadata_ref(
            hir_def::ty::MetadataKind::CatalogRef,
            "Справочник1".to_string(),
            &bsl_types::testing::RootConfigCtx,
        );
        let doc_obj = db.metadata_ref(
            hir_def::ty::MetadataKind::DocumentObject,
            "Документ1".to_string(),
            &bsl_types::testing::RootConfigCtx,
        );
        let samples = [
            db.number(None, None),
            db.string(None, false),
            db.boolean(),
            db.date(bsl_types::facet::DateComponent::DateTime),
            db.undefined(),
            db.null(),
            db.array(None),
            db.structure(None),
            catalog_ref,
            doc_obj,
            db.platform_object("ЗаписьJSON".to_string()),
            db.any(),
        ];
        let unknown = db.unknown();

        // Commutativity of Union under both assignability and coercibility.
        for &a in &samples {
            for &b in &samples {
                let ab = db.union(vec![a, b]);
                let ba = db.union(vec![b, a]);
                assert!(is_assignable(&db, ab, ba), "union({a:?}, {b:?}) <= union({b:?}, {a:?})");
                assert!(is_assignable(&db, ba, ab), "union({b:?}, {a:?}) <= union({a:?}, {b:?})");
                for &target in &samples {
                    assert_eq!(
                        is_assignable(&db, ab, target),
                        is_assignable(&db, ba, target),
                        "assignable LHS order must not matter for ({a:?}, {b:?}) -> {target:?}"
                    );
                    assert_eq!(
                        is_assignable(&db, target, ab),
                        is_assignable(&db, target, ba),
                        "assignable RHS order must not matter for {target:?} -> ({a:?}, {b:?})"
                    );
                    assert_eq!(
                        is_coercible_to(&db, ab, target),
                        is_coercible_to(&db, ba, target),
                        "coercible LHS order must not matter for ({a:?}, {b:?}) -> {target:?}"
                    );
                    assert_eq!(
                        is_coercible_to(&db, target, ab),
                        is_coercible_to(&db, target, ba),
                        "coercible RHS order must not matter for {target:?} -> ({a:?}, {b:?})"
                    );
                }
            }
        }

        // Unknown stays universally compatible and order-independent in Union,
        // and Any absorbs any sibling arm.
        let any = db.any();
        for &a in &samples {
            assert_eq!(
                db.union(vec![a, unknown]),
                db.union(vec![unknown, a]),
                "Union with Unknown must be order-independent for {a:?}"
            );
            assert_eq!(db.union(vec![a, any]), any, "Union({a:?}, Any) must absorb into Any");
            assert_eq!(db.union(vec![any, a]), any, "Union(Any, {a:?}) must absorb into Any");
            assert!(is_assignable(&db, unknown, a), "Unknown must be assignable to {a:?}");
            assert!(is_assignable(&db, a, unknown), "{a:?} must be assignable to Unknown");
            assert!(is_coercible_to(&db, unknown, a), "Unknown must be coercible to {a:?}");
            assert!(is_coercible_to(&db, a, unknown), "{a:?} must be coercible to Unknown");
        }

        // Target-union monotonicity for the subtyping lattice: widening an expected
        // slot `a` to `Union(a, b)` must never reject a value that `a` alone already
        // accepts. (Argument-boundary `is_coercible_to` intentionally restricts bare
        // `String` auto-stringification to non-union `String` slots.)
        for &from in &samples {
            for &a in &samples {
                if !is_assignable(&db, from, a) {
                    continue;
                }
                for &b in &samples {
                    let ab = db.union(vec![a, b]);
                    let ba = db.union(vec![b, a]);
                    assert!(
                        is_assignable(&db, from, ab) && is_assignable(&db, from, ba),
                        "widening target {a:?} with {b:?} must preserve assignability of {from:?}"
                    );
                }
            }
        }
    }
}
