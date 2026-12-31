//! Single source of truth for platform type NAMES recognised beyond the generated
//! corpus. Both the concrete→generic subtype bridges ([`crate::subtype`]) and the
//! type-ref lowering gate ([`crate::lower`]) consult these tables, so a parameter
//! documented with a known generic / real-but-uncorpused name keeps a nominal
//! `PlatformObject` (the bridges can then match the concrete value), while a name
//! that resolves to nothing — a doc-comment typo (`СпискоЗначений`) or free prose
//! (`документ`, `если`) — degrades to Unknown rather than minting a phantom that
//! only ever produces false positives.
//!
//! BSL identifiers fold case (Cyrillic included), so all comparison goes through
//! [`name_eq_ci`], never `eq_ignore_ascii_case` alone.

use bsl_metadata::MdoType;
use stdx::case::CaseExt;

/// Case-insensitive match of `actual` against a `(ru, en)` canonical name pair.
pub(crate) fn name_eq_ci(actual: &str, ru: &str, en: &str) -> bool {
    actual.eq_ignore_ascii_case(en) || actual.fold_lower() == ru.fold_lower()
}

/// Unwrap the awaited result of an `Обещание` / `Promise` expression.
/// Platform facts carry the `Обещание` wrapper without its resolved value type,
/// so awaiting a promise (or a union containing one) yields `Unknown`, while
/// awaiting a non-promise value preserves its type.
pub(crate) fn unwrap_awaited_promise<DB: bsl_types::intern::TypeKernelDb + ?Sized>(
    db: &DB,
    ty: bsl_types::kind::TypeId,
) -> bsl_types::kind::TypeId {
    use bsl_types::builders::Builders;
    use bsl_types::kind::{TypeId, TypeKind};
    let is_promise = |id: TypeId| match db.lookup_type(id) {
        TypeKind::PlatformObject(facet) => name_eq_ci(facet.name.as_str(), "Обещание", "Promise"),
        _ => false,
    };
    match db.lookup_type(ty) {
        TypeKind::PlatformObject(_) if is_promise(ty) => db.unknown(),
        TypeKind::Union(members) if members.iter().any(|&m| is_promise(m)) => db.unknown(),
        _ => ty,
    }
}

/// Generic manager type name per metadata kind. The single definition behind both
/// `subtype::generic_manager_names` and the lowering gate.
pub(crate) const MANAGER_NAMES: &[(MdoType, &str, &str)] = &[
    (MdoType::Catalog, "СправочникМенеджер", "CatalogManager"),
    (MdoType::Document, "ДокументМенеджер", "DocumentManager"),
    (MdoType::Enum, "ПеречислениеМенеджер", "EnumManager"),
    (MdoType::InformationRegister, "РегистрСведенийМенеджер", "InformationRegisterManager"),
    (MdoType::AccumulationRegister, "РегистрНакопленияМенеджер", "AccumulationRegisterManager"),
    (MdoType::AccountingRegister, "РегистрБухгалтерииМенеджер", "AccountingRegisterManager"),
    (MdoType::CalculationRegister, "РегистрРасчетаМенеджер", "CalculationRegisterManager"),
    (MdoType::ExchangePlan, "ПланОбменаМенеджер", "ExchangePlanManager"),
    (MdoType::ChartOfAccounts, "ПланСчетовМенеджер", "ChartOfAccountsManager"),
    (
        MdoType::ChartOfCharacteristicTypes,
        "ПланВидовХарактеристикМенеджер",
        "ChartOfCharacteristicTypesManager",
    ),
    (
        MdoType::ChartOfCalculationTypes,
        "ПланВидовРасчетаМенеджер",
        "ChartOfCalculationTypesManager",
    ),
    (MdoType::Task, "ЗадачаМенеджер", "TaskManager"),
    (MdoType::BusinessProcess, "БизнесПроцессМенеджер", "BusinessProcessManager"),
    (MdoType::DataProcessor, "ОбработкаМенеджер", "DataProcessorManager"),
    (MdoType::Report, "ОтчетМенеджер", "ReportManager"),
    (MdoType::Queue, "ОчередьМенеджер", "QueueManager"),
];

/// Generic object type name per metadata kind. SSoT behind both
/// `subtype::generic_object_names` and the lowering gate.
pub(crate) const OBJECT_NAMES: &[(MdoType, &str, &str)] = &[
    (MdoType::Catalog, "СправочникОбъект", "CatalogObject"),
    (MdoType::Document, "ДокументОбъект", "DocumentObject"),
    (MdoType::Task, "ЗадачаОбъект", "TaskObject"),
    (MdoType::BusinessProcess, "БизнесПроцессОбъект", "BusinessProcessObject"),
    (MdoType::ExchangePlan, "ПланОбменаОбъект", "ExchangePlanObject"),
    (MdoType::ChartOfAccounts, "ПланСчетовОбъект", "ChartOfAccountsObject"),
    (
        MdoType::ChartOfCharacteristicTypes,
        "ПланВидовХарактеристикОбъект",
        "ChartOfCharacteristicTypesObject",
    ),
    (MdoType::ChartOfCalculationTypes, "ПланВидовРасчетаОбъект", "ChartOfCalculationTypesObject"),
    (MdoType::DataProcessor, "ОбработкаОбъект", "DataProcessorObject"),
    (MdoType::Report, "ОтчетОбъект", "ReportObject"),
    (MdoType::ExternalDataProcessor, "ВнешняяОбработкаОбъект", "ExternalDataProcessorObject"),
    (MdoType::ExternalReport, "ВнешнийОтчетОбъект", "ExternalReportObject"),
];

pub(crate) fn manager_name_for(mdo: MdoType) -> Option<(&'static str, &'static str)> {
    MANAGER_NAMES.iter().find(|(m, _, _)| *m == mdo).map(|(_, ru, en)| (*ru, *en))
}

pub(crate) fn object_name_for(mdo: MdoType) -> Option<(&'static str, &'static str)> {
    OBJECT_NAMES.iter().find(|(m, _, _)| *m == mdo).map(|(_, ru, en)| (*ru, *en))
}

/// Generic form-control name per element kind. SSoT behind
/// `subtype::generic_form_control_names`, the lowering gate, and `hir-def` doc parsing.
pub(crate) use hir_def::docs::{form_control_name_for, FORM_CONTROL_KINDS};

/// One of the generic form-item kinds (`ПолеФормы`, `ГруппаФормы`, …).
pub(crate) fn is_form_control_type_name(name: &str) -> bool {
    FORM_CONTROL_KINDS
        .iter()
        .filter_map(|kind| form_control_name_for(*kind))
        .any(|(ru, en)| name_eq_ci(name, ru, en))
}

/// The four form-data container family names. SSoT behind the FormData arm of
/// `subtype::is_concrete_to_generic_platform_bridge` and the lowering gate.
pub(crate) use hir_def::docs::FORM_DATA_NAMES;

/// Tabular-section row, allow-listed separately because the row rewrite in method
/// lookup and the subtype bridge key on it while the corpus does not list it.
/// Both the spaced platform spelling and the compact doc-comment spelling are
/// recognised so the row bridge ([`crate::subtype`]) matches whichever a parameter
/// is documented with — keeping the compact form nominal in the lowering gate
/// would otherwise reintroduce a false mismatch the bridge cannot clear.
pub(crate) fn is_tabular_row_name(name: &str) -> bool {
    hir_def::docs::is_tabular_row_type_name(name)
}

/// The form-collection row item (ДанныеФормыЭлементКоллекции) — what a
/// tabular-section row is at runtime on a managed form.
pub(crate) fn is_form_data_collection_item_type_name(name: &str) -> bool {
    stdx::case::eq_ignore_case(name, "ДанныеФормыЭлементКоллекции")
        || stdx::case::eq_ignore_case(name, "FormDataCollectionItem")
}

/// Generic row spellings that must collapse back onto the concrete
/// `TabularSectionRow` facet: the platform row name and the form-data row
/// item the same facet represents on a managed form.
pub(crate) fn is_row_like_platform_type_name(name: &str) -> bool {
    is_tabular_row_name(name) || is_form_data_collection_item_type_name(name)
}

/// Names every concrete→generic bridge accepts as a target (manager, object,
/// form control, form-data container, tabular section/row). Reused by the lowering
/// gate so a parameter documented with one of them keeps its nominal phantom.
pub(crate) fn is_generic_bridge_target_name(name: &str) -> bool {
    let pair = |(ru, en): &(&str, &str)| name_eq_ci(name, ru, en);
    MANAGER_NAMES.iter().any(|(_, ru, en)| name_eq_ci(name, ru, en))
        || OBJECT_NAMES.iter().any(|(_, ru, en)| name_eq_ci(name, ru, en))
        || FORM_CONTROL_KINDS
            .iter()
            .filter_map(|k| form_control_name_for(*k))
            .any(|(ru, en)| name_eq_ci(name, ru, en))
        || FORM_DATA_NAMES.iter().any(pair)
        || name_eq_ci(name, "ТабличнаяЧасть", "TabularSection")
        || is_tabular_row_name(name)
        || hir_def::ty::MetadataKind::is_selection_type_name(name)
}

use hir_def::docs::NON_CORPUS_SINGLETONS;

const MODULE_BACKED_SINGLETONS: &[(&str, &str)] = &[
    (crate::form_self::ORDINARY_FORM_TYPE_NAME, "Form"),
    ("УправляемаяФорма", "ManagedForm"),
    (crate::form_self::FORM_TYPE_NAME, "ClientApplicationForm"),
    ("ФормаУправляемогоПриложения", "ManagedApplicationForm"),
    ("НаборЗаписей", "RecordSet"),
    ("НаборЗаписейРегистра", "RegisterRecordSet"),
    ("КонстантаМенеджерЗначения", "ConstantValueManager"),
    ("ОбщийМодуль", "CommonModule"),
];

/// Whether a nominal `PlatformObject` name denotes a module-backed value whose export
/// properties can alias a module-level `Перем` (`ЭтотОбъект`, `ЭтаФорма`, manager,
/// record set, or common module).
pub(crate) fn is_module_backed_platform_object_name(name: &str) -> bool {
    OBJECT_NAMES.iter().any(|(_, ru, en)| name_eq_ci(name, ru, en))
        || MANAGER_NAMES.iter().any(|(_, ru, en)| name_eq_ci(name, ru, en))
        || is_register_record_family(name)
        || MODULE_BACKED_SINGLETONS.iter().any(|(ru, en)| name_eq_ci(name, ru, en))
}

/// The exactly-named half of [`is_known_non_corpus_type_name`]. Everything that
/// predicate matches beyond this is a guess about the platform — a prefix/suffix
/// shape, or a prefix × suffix product whose members are not all real types
/// (there is no record manager for an accumulation register, no record key for a
/// sequence). Guessing is right for a doc comment, where a real type must not
/// degrade. A name that arrived as a *value* needs the opposite polarity — an
/// unrecognised phantom there produces nothing but a false `TypeMismatch` — so it
/// asks only for the names that are known exactly.
pub(crate) fn is_exact_non_corpus_type_name(name: &str) -> bool {
    is_generic_bridge_target_name(name)
        || NON_CORPUS_SINGLETONS.iter().any(|(ru, en)| name_eq_ci(name, ru, en))
}

/// Whether `a` and `b` are Russian/English spellings of the same non-corpus singleton type.
pub(crate) fn is_same_non_corpus_singleton(a: &str, b: &str) -> bool {
    NON_CORPUS_SINGLETONS.iter().any(|(ru, en)| name_eq_ci(a, ru, en) && name_eq_ci(b, ru, en))
}

/// Pre-rename type names the platform still compiles in `Новый` although the help
/// corpus lists only the current name; stock library code still uses the old ones.
/// Not exhaustive: the corpus cannot enumerate what it omits.
const LEGACY_PLATFORM_TYPE_NAMES: &[&str] = &[
    // renamed to `БлокировкаСеансов`
    "БлокировкаУстановкиСоединений",
];

pub(crate) fn is_legacy_platform_type_name(name: &str) -> bool {
    let lc = name.fold_lower();
    LEGACY_PLATFORM_TYPE_NAMES.iter().any(|legacy| legacy.fold_lower() == lc)
}

/// Real platform types the generated corpus omits but the type system still
/// produces by other means — form controls/collections, managed-form family and
/// its extensions, external components, metadata-object descriptions, register
/// records / record sets / keys. A doc-typed parameter naming one of these must
/// keep a nominal `PlatformObject`, never degrade to Unknown.
pub(crate) fn is_known_non_corpus_type_name(name: &str) -> bool {
    if is_exact_non_corpus_type_name(name) {
        return true;
    }

    let lc = name.fold_lower();
    // Serialisation / DOM type families the corpus enumerates only partially: a
    // platform name glues the latin XDTO / XML / DOM tag onto a Cyrillic root
    // (ТипXDTO, ФабрикаXDTO, СтрокаXML, УзелDOM, …). Requiring a Cyrillic letter
    // immediately before the tag keeps those while rejecting pure-latin prose that
    // merely ends in the same letters (`Random`, `Freedom`); a Cyrillic-only typo
    // like `ОбъектХДТО` carries no latin tag and degrades to Unknown.
    if has_cyrillic_rooted_suffix(&lc) {
        return true;
    }
    // Metadata-object descriptions and managed-form extensions (SSoT in `hir-def::docs`).
    if hir_def::docs::is_metadata_object_desc_type_name(&lc)
        || hir_def::docs::is_form_extension_type_name(&lc)
    {
        return true;
    }
    // Register records / record sets / keys: <register-kind><record-suffix> with no
    // trailing «Имя…» template placeholder (those are doc-comment scaffolding, not
    // types, and must degrade).
    is_register_record_family(name)
}

const REGISTER_PREFIXES: &[(&str, &str)] = &[
    ("РегистрСведений", "InformationRegister"),
    ("РегистрНакопления", "AccumulationRegister"),
    ("РегистрБухгалтерии", "AccountingRegister"),
    ("РегистрРасчета", "CalculationRegister"),
    ("Перерасчет", "Recalculation"),
    ("Последовательность", "Sequence"),
];

const RECORD_SUFFIXES: &[(&str, &str)] = &[
    ("НаборЗаписей", "RecordSet"),
    ("Запись", "Record"),
    ("КлючЗаписи", "RecordKey"),
    ("МенеджерЗаписи", "RecordManager"),
];

/// Metadata kinds with values of their own beyond [`MANAGER_NAMES`] that have [`MdoType`] variants.
const EXTRA_VALUE_MDO_TYPES: &[MdoType] =
    &[MdoType::Constant, MdoType::ExternalDataProcessor, MdoType::ExternalReport];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueFacet {
    Ref,
    Object,
    Manager,
    ValueManager,
    Selection,
    List,
    TabularSection,
    TabularSectionRow,
}

/// What a metadata kind's name is followed by in the types of its values (pre-folded lowercase),
/// the platform facet it names, and how many names come after the dot: the object, and the
/// section too when the value belongs to one.
const VALUE_SUFFIXES: &[(&str, &str, ValueFacet, usize)] = &[
    ("ссылка", "ref", ValueFacet::Ref, 1),
    ("объект", "object", ValueFacet::Object, 1),
    ("менеджер", "manager", ValueFacet::Manager, 1),
    ("менеджерзначения", "valuemanager", ValueFacet::ValueManager, 1),
    ("выборка", "selection", ValueFacet::Selection, 1),
    ("список", "list", ValueFacet::List, 1),
    ("табличнаячасть", "tabularsection", ValueFacet::TabularSection, 2),
    ("табличнаячастьстрока", "tabularsectionrow", ValueFacet::TabularSectionRow, 2),
];

fn mdo_supports_value_facet(mdo: MdoType, facet: ValueFacet) -> bool {
    match facet {
        ValueFacet::Ref => matches!(
            mdo,
            MdoType::Catalog
                | MdoType::Document
                | MdoType::Enum
                | MdoType::ExchangePlan
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfCalculationTypes
                | MdoType::Task
                | MdoType::BusinessProcess
        ),
        ValueFacet::Object | ValueFacet::TabularSection | ValueFacet::TabularSectionRow => {
            matches!(
                mdo,
                MdoType::Catalog
                    | MdoType::Document
                    | MdoType::ExchangePlan
                    | MdoType::ChartOfAccounts
                    | MdoType::ChartOfCharacteristicTypes
                    | MdoType::ChartOfCalculationTypes
                    | MdoType::Task
                    | MdoType::BusinessProcess
                    | MdoType::DataProcessor
                    | MdoType::Report
                    | MdoType::ExternalDataProcessor
                    | MdoType::ExternalReport
            )
        }
        ValueFacet::Manager => {
            mdo == MdoType::Constant || MANAGER_NAMES.iter().any(|(m, _, _)| *m == mdo)
        }
        ValueFacet::ValueManager => mdo == MdoType::Constant,
        ValueFacet::Selection => matches!(
            mdo,
            MdoType::Catalog
                | MdoType::Document
                | MdoType::ExchangePlan
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfCalculationTypes
                | MdoType::Task
                | MdoType::BusinessProcess
                | MdoType::InformationRegister
                | MdoType::AccumulationRegister
                | MdoType::AccountingRegister
                | MdoType::CalculationRegister
        ),
        ValueFacet::List => matches!(
            mdo,
            MdoType::Catalog
                | MdoType::Document
                | MdoType::Enum
                | MdoType::ExchangePlan
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfCalculationTypes
                | MdoType::Task
                | MdoType::BusinessProcess
                | MdoType::InformationRegister
                | MdoType::AccumulationRegister
                | MdoType::AccountingRegister
                | MdoType::CalculationRegister
        ),
    }
}

/// Exact platform dotted type prefixes backed by a modelled [`MdoType`] beyond the regular
/// `<Kind><Facet>` suffix table (verified against `platform_facts.json`).
const SPECIAL_MDO_PREFIXES: &[(&str, &str, MdoType)] = &[
    ("ТочкаМаршрутаБизнесПроцессаСсылка", "BusinessProcessRoutePointRef", MdoType::BusinessProcess),
    ("КонстантаКлючЗначения", "ConstantValueKey", MdoType::Constant),
    ("ПланСчетовВидыСубконто", "ChartOfAccountsExtDimensionTypes", MdoType::ChartOfAccounts),
    (
        "ПланСчетовВидыСубконтоСтрока",
        "ChartOfAccountsExtDimensionTypesRow",
        MdoType::ChartOfAccounts,
    ),
    ("РегистрБухгалтерииСубконто", "AccountingRegisterExtDimensions", MdoType::AccountingRegister),
    ("ПерерасчетыМенеджер", "RecalcsManager", MdoType::CalculationRegister),
    ("БазовыеВидыРасчета", "BaseCalculationTypes", MdoType::ChartOfCalculationTypes),
    ("БазовыеВидыРасчетаСтрока", "BaseCalculationTypesRow", MdoType::ChartOfCalculationTypes),
    ("ВедущиеВидыРасчета", "LeadingCalculationTypes", MdoType::ChartOfCalculationTypes),
    ("ВедущиеВидыРасчетаСтрока", "LeadingCalculationTypesRow", MdoType::ChartOfCalculationTypes),
    ("ВытесняющиеВидыРасчета", "DisplacingCalculationTypes", MdoType::ChartOfCalculationTypes),
    (
        "ВытесняющиеВидыРасчетаСтрока",
        "DisplacingCalculationTypesRow",
        MdoType::ChartOfCalculationTypes,
    ),
    ("ВнешнийИсточникДанныхМенеджер", "ExternalDataSourceManager", MdoType::ExternalDataSource),
    (
        "ВнешнийИсточникДанныхКубыМенеджер",
        "ExternalDataSourceCubesManager",
        MdoType::ExternalDataSource,
    ),
    (
        "ВнешнийИсточникДанныхТаблицыМенеджер",
        "ExternalDataSourceTablesManager",
        MdoType::ExternalDataSource,
    ),
];

/// Kind of metadata object addressed by a dotted value-type prefix (`СправочникСсылка`,
/// `РегистрСведенийНаборЗаписей`, `ЖурналДокументовВыборка`, `ДокументТабличнаяЧастьСтрока`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataValuePrefix {
    Mdo(MdoType),
    DocumentJournal,
    /// Platform register kinds (`Перерасчет*`, `Последовательность*`) not modelled in `ConfigsDatabase`.
    UnmodelledRegister,
}

/// Resolves a dotted value-type prefix (`prefix` followed by `names` dot-separated segments)
/// to the metadata kind it names, enforcing valid 1C platform kind+facet combinations.
pub(crate) fn metadata_value_prefix(prefix: &str, names: usize) -> Option<MetadataValuePrefix> {
    let lc = prefix.fold_lower().replace('ё', "е");
    if names == 1 {
        if let Some(reg) = register_record_family_kind(prefix) {
            return Some(reg);
        }
        for &(ru, en, mdo) in SPECIAL_MDO_PREFIXES {
            if lc == ru.fold_lower().replace('ё', "е") || prefix.eq_ignore_ascii_case(en) {
                return Some(MetadataValuePrefix::Mdo(mdo));
            }
        }
    }
    for &(ru_suf, en_suf, facet, expected) in VALUE_SUFFIXES {
        if names != expected {
            continue;
        }
        let kinds = MANAGER_NAMES
            .iter()
            .map(|(mdo, _, _)| *mdo)
            .chain(EXTRA_VALUE_MDO_TYPES.iter().copied());
        if let Some(stem) = lc.strip_suffix(ru_suf) {
            if stem == "журналдокументов" {
                return matches!(
                    facet,
                    ValueFacet::Manager | ValueFacet::Selection | ValueFacet::List
                )
                .then_some(MetadataValuePrefix::DocumentJournal);
            }
            if matches!(stem, "перерасчет" | "последовательность") {
                return (facet == ValueFacet::Manager)
                    .then_some(MetadataValuePrefix::UnmodelledRegister);
            }
            for mdo in kinds {
                if stem == mdo.russian_name().fold_lower().replace('ё', "е") {
                    return mdo_supports_value_facet(mdo, facet)
                        .then_some(MetadataValuePrefix::Mdo(mdo));
                }
            }
        } else if let Some(stem) = lc.strip_suffix(en_suf) {
            if stem.eq_ignore_ascii_case("DocumentJournal") {
                return matches!(
                    facet,
                    ValueFacet::Manager | ValueFacet::Selection | ValueFacet::List
                )
                .then_some(MetadataValuePrefix::DocumentJournal);
            }
            if stem.eq_ignore_ascii_case("Recalculation") || stem.eq_ignore_ascii_case("Sequence") {
                return (facet == ValueFacet::Manager)
                    .then_some(MetadataValuePrefix::UnmodelledRegister);
            }
            for mdo in kinds {
                if stem.eq_ignore_ascii_case(mdo.english_name()) {
                    return mdo_supports_value_facet(mdo, facet)
                        .then_some(MetadataValuePrefix::Mdo(mdo));
                }
            }
        }
    }
    None
}

/// Whether `prefix`, followed by `names` more names, spells a valid 1C metadata value type
/// (`СправочникВыборка.Валюты`, `ДокументТабличнаяЧастьСтрока.Заказ.Товары`).
pub(crate) fn is_metadata_value_type(prefix: &str, names: usize) -> bool {
    metadata_value_prefix(prefix, names).is_some()
}

/// True when `lc` (already lower-cased) ends in a latin XDTO/XML/DOM tag that is
/// glued to a Cyrillic root — the shape of the platform serialisation/DOM types.
fn has_cyrillic_rooted_suffix(lc: &str) -> bool {
    ["xdto", "xml", "dom"].iter().any(|tag| {
        lc.strip_suffix(tag)
            .and_then(|stem| stem.chars().next_back())
            .is_some_and(|c| c.is_alphabetic() && !c.is_ascii())
    })
}

fn register_record_family_kind(name: &str) -> Option<MetadataValuePrefix> {
    let normalized = name.fold_lower().replace('ё', "е");
    for &(p_ru, p_en) in REGISTER_PREFIXES {
        for &(s_ru, s_en) in RECORD_SUFFIXES {
            if s_en == "RecordManager" && p_en != "InformationRegister" {
                continue;
            }
            if s_en == "RecordKey" && matches!(p_en, "Recalculation" | "Sequence") {
                continue;
            }
            let ru = format!("{p_ru}{s_ru}").fold_lower().replace('ё', "е");
            let en = format!("{p_en}{s_en}");
            if normalized == ru || name.eq_ignore_ascii_case(&en) {
                return Some(match p_en {
                    "InformationRegister" => MetadataValuePrefix::Mdo(MdoType::InformationRegister),
                    "AccumulationRegister" => {
                        MetadataValuePrefix::Mdo(MdoType::AccumulationRegister)
                    }
                    "AccountingRegister" => MetadataValuePrefix::Mdo(MdoType::AccountingRegister),
                    "CalculationRegister" => MetadataValuePrefix::Mdo(MdoType::CalculationRegister),
                    _ => MetadataValuePrefix::UnmodelledRegister,
                });
            }
        }
    }
    None
}

fn is_register_record_family(name: &str) -> bool {
    register_record_family_kind(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_and_object_tables_round_trip() {
        assert_eq!(
            manager_name_for(MdoType::Document),
            Some(("ДокументМенеджер", "DocumentManager"))
        );
        assert_eq!(object_name_for(MdoType::Catalog), Some(("СправочникОбъект", "CatalogObject")));
        assert!(manager_name_for(MdoType::Constant).is_none());
    }

    /// Diagnostics and hover name an object by `display_label`, so it must be the
    /// spelling the platform reads: `ОтчетОбъект`, not `ОтчётОбъект`.
    #[test]
    fn an_object_kind_is_displayed_by_its_platform_type_name() {
        for &(mdo, ru, en) in OBJECT_NAMES {
            let kind = hir_def::ty::MetadataKind::object_kind_for(mdo)
                .unwrap_or_else(|| panic!("{mdo:?} has an object kind"));
            assert_eq!(kind.display_label(base_db::Locale::Ru), ru, "{mdo:?}");
            assert_eq!(kind.display_label(base_db::Locale::En), en, "{mdo:?}");
        }
    }

    #[test]
    fn generic_bridge_targets_recognised_case_insensitively() {
        for n in [
            "ДокументМенеджер",
            "documentmanager",
            "СправочникОбъект",
            "ТаблицаФормы",
            "ДанныеФормыДерево",
            "ТабличнаяЧасть",
        ] {
            assert!(is_generic_bridge_target_name(n), "{n} must be a bridge target");
        }
    }

    #[test]
    fn real_uncorpused_families_recognised() {
        for n in [
            "ОбъектМетаданных",
            "ОбъектМетаданныхСправочник",
            "РасширениеУправляемойФормыДляОбъектов",
            "ВнешняяКомпонента",
            "ОбъектВнешнейКомпоненты",
            "УправляемаяФорма",
            "ЭлементФормы",
            "РегистрСведенийНаборЗаписей",
            "РегистрБухгалтерииЗапись",
            "РегистрНакопленияКлючЗаписи",
            "НаборЗаписей",
            "ТипXDTO",
            "СтрокаXML",
            "УзелDOM",
            "СтрокаТабличнойЧасти",
        ] {
            assert!(is_known_non_corpus_type_name(n), "{n} must be recognised as a real type");
        }
    }

    #[test]
    fn typos_prose_and_placeholders_are_not_recognised() {
        for n in [
            "СпискоЗначений",
            "документ",
            "Структра",
            "Соответсвие",
            "если",
            "истина",
            "СправочникОбъектИмяСправочника",
            "РегистрСведенийНаборЗаписейИмяРегистраСведений",
            "Контрагент",
            "Номенклатура",
            // Pure-latin prose that merely ends in a serialisation/DOM tag must
            // NOT be mistaken for an XDTO/XML/DOM type.
            "Random",
            "Freedom",
            "ОбъектХДТО",
        ] {
            assert!(
                !is_known_non_corpus_type_name(n),
                "{n} must NOT be recognised (degrades to Unknown)"
            );
        }
    }
}
