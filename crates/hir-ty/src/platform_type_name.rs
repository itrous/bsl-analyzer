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

use bsl_metadata::{FormElementKind, MdoType};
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
/// `subtype::generic_form_control_names` and the lowering gate.
pub(crate) fn form_control_name_for(kind: FormElementKind) -> Option<(&'static str, &'static str)> {
    use FormElementKind as K;
    Some(match kind {
        K::Table => ("ТаблицаФормы", "FormTable"),
        K::Field => ("ПолеФормы", "FormField"),
        K::Group | K::UsualGroup | K::Pages | K::Page | K::CommandBar | K::ButtonGroup => {
            ("ГруппаФормы", "FormGroup")
        }
        K::Button => ("КнопкаФормы", "FormButton"),
        K::Decoration => ("ДекорацияФормы", "FormDecoration"),
        K::Addition => ("ДополнениеЭлементаФормы", "FormItemAddition"),
        K::Other => return None,
    })
}

const FORM_CONTROL_KINDS: &[FormElementKind] = &[
    FormElementKind::Table,
    FormElementKind::Field,
    FormElementKind::Group,
    FormElementKind::Button,
    FormElementKind::Decoration,
    FormElementKind::Addition,
];

/// One of the generic form-item kinds (`ПолеФормы`, `ГруппаФормы`, …).
pub(crate) fn is_form_control_type_name(name: &str) -> bool {
    FORM_CONTROL_KINDS
        .iter()
        .filter_map(|kind| form_control_name_for(*kind))
        .any(|(ru, en)| name_eq_ci(name, ru, en))
}

/// The four form-data container family names. SSoT behind the FormData arm of
/// `subtype::is_concrete_to_generic_platform_bridge` and the lowering gate.
pub(crate) const FORM_DATA_NAMES: &[(&str, &str)] = &[
    ("ДанныеФормыСтруктура", "FormDataStructure"),
    ("ДанныеФормыКоллекция", "FormDataCollection"),
    ("ДанныеФормыСтруктураСКоллекцией", "FormDataStructureAndCollection"),
    ("ДанныеФормыДерево", "FormDataTree"),
];

/// Tabular-section row, allow-listed separately because the row rewrite in method
/// lookup and the subtype bridge key on it while the corpus does not list it.
/// Both the spaced platform spelling and the compact doc-comment spelling are
/// recognised so the row bridge ([`crate::subtype`]) matches whichever a parameter
/// is documented with — keeping the compact form nominal in the lowering gate
/// would otherwise reintroduce a false mismatch the bridge cannot clear.
pub(crate) fn is_tabular_row_name(name: &str) -> bool {
    let lc = name.trim().fold_lower();
    lc == "строка табличной части"
        || lc == "line of a tabular section"
        || lc == "строкатабличнойчасти"
        || lc == "tabularsectionrow"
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
}

const NON_CORPUS_SINGLETONS: &[(&str, &str)] = &[
    // Form control base + collections + the legacy "control".
    ("ЭлементФормы", "FormControl"),
    ("КоллекцияЭлементовФормы", "FormItemsCollection"),
    ("ЭлементУправления", "ManagedFormControl"),
    // Managed form and its version-older / application-scoped spellings.
    ("УправляемаяФорма", "ManagedForm"),
    ("ФормаКлиентскогоПриложения", "ClientApplicationForm"),
    ("ФормаУправляемогоПриложения", "ManagedApplicationForm"),
    // External component.
    ("ВнешняяКомпонента", "AddIn"),
    ("ОбъектВнешнейКомпоненты", "ExternalComponentObject"),
    // Bare register record set.
    ("НаборЗаписей", "RecordSet"),
    ("НаборЗаписейРегистра", "RegisterRecordSet"),
    // Constant value manager (the corpus enumerates the metadata-kind managers
    // but not the constant one).
    ("КонстантаМенеджерЗначения", "ConstantValueManager"),
    // Form attribute collection.
    ("РеквизитФормыКоллекция", "FormAttributeCollection"),
    // Asynchronous call result (absent from the help corpus `types` table).
    ("Обещание", "Promise"),
];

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
    // Metadata-object descriptions: ОбъектМетаданных, ОбъектМетаданныхКонфигурация,
    // ОбъектМетаданных<Вид> (ОбъектМетаданныхСправочник, …).
    if lc.starts_with("объектметаданных") || lc.starts_with("metadataobject") {
        return true;
    }
    // Managed-form extensions: РасширениеУправляемойФормыДля*,
    // Расширение(Поля|Таблицы|Группы…)Формы*,
    // РасширениеФормыКлиентскогоПриложенияДля*.
    if (lc.starts_with("расширение") && lc.contains("форм")) || lc.contains("formextension")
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

/// What a metadata kind's name is followed by in the types of its values (pre-folded lowercase),
/// and how many names come after the dot: the object, and the section too when the value belongs
/// to one.
const VALUE_SUFFIXES: &[(&str, &str, usize)] = &[
    ("ссылка", "ref", 1),
    ("объект", "object", 1),
    ("менеджер", "manager", 1),
    ("менеджерзначения", "valuemanager", 1),
    ("выборка", "selection", 1),
    ("список", "list", 1),
    ("табличнаячасть", "tabularsection", 2),
    ("табличнаячастьстрока", "tabularsectionrow", 2),
];

/// Whether `prefix`, followed by `names` more names, spells the type of a metadata object's
/// value: `СправочникВыборка.Валюты`, `ДокументТабличнаяЧастьСтрока.Заказ.Товары`. The product
/// of kinds and suffixes holds names the platform lacks, which is harmless in a doc comment.
pub(crate) fn is_metadata_value_type(prefix: &str, names: usize) -> bool {
    if names == 1 && is_register_record_family(prefix) {
        return true;
    }
    let lc = prefix.fold_lower();
    VALUE_SUFFIXES.iter().any(|&(ru_suf, en_suf, expected)| {
        if names != expected {
            return false;
        }
        let mut kinds = MANAGER_NAMES
            .iter()
            .map(|(mdo, _, _)| *mdo)
            .chain(EXTRA_VALUE_MDO_TYPES.iter().copied())
            .map(|mdo| (mdo.russian_name(), mdo.english_name()))
            .chain(std::iter::once(("ЖурналДокументов", "DocumentJournal")));
        if let Some(stem) = lc.strip_suffix(ru_suf) {
            kinds.any(|(kind_ru, _)| stem == kind_ru.fold_lower())
        } else if let Some(stem) = lc.strip_suffix(en_suf) {
            kinds.any(|(_, kind_en)| stem.eq_ignore_ascii_case(kind_en))
        } else {
            false
        }
    })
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

fn is_register_record_family(name: &str) -> bool {
    REGISTER_PREFIXES.iter().any(|(p_ru, p_en)| {
        RECORD_SUFFIXES.iter().any(|(s_ru, s_en)| {
            name_eq_ci(name, &format!("{p_ru}{s_ru}"), &format!("{p_en}{s_en}"))
        })
    })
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
