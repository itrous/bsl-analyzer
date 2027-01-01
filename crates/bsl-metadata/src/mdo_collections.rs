//! Single source of truth for 1C:Enterprise metadata collection names:
//! Designer/EDT XML directory names, English/Russian singular and plural names,
//! and their link to [`MdoType`].

use crate::MdoType;
use stdx::case::CaseExt;

/// Canonical vocabulary entry for one 1C metadata collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdoCollectionInfo {
    pub xml_dir: &'static str,
    pub en_singular: &'static str,
    pub ru_singular: &'static str,
    pub ru_plural: &'static str,
    pub mdo_type: Option<MdoType>,
    /// Whether the singular/plural EN/RU spellings of this collection are
    /// forbidden as user-defined metadata object/member names.
    pub forbidden_as_mdo_name: bool,
}

const fn mdo_entry(
    mdo: MdoType,
    xml_dir: &'static str,
    ru_plural: &'static str,
    forbidden_as_mdo_name: bool,
) -> MdoCollectionInfo {
    MdoCollectionInfo {
        xml_dir,
        en_singular: mdo.english_name(),
        ru_singular: mdo.russian_name(),
        ru_plural,
        mdo_type: Some(mdo),
        forbidden_as_mdo_name,
    }
}

const fn entry(
    xml_dir: &'static str,
    en_singular: &'static str,
    ru_singular: &'static str,
    ru_plural: &'static str,
    forbidden_as_mdo_name: bool,
) -> MdoCollectionInfo {
    MdoCollectionInfo {
        xml_dir,
        en_singular,
        ru_singular,
        ru_plural,
        mdo_type: None,
        forbidden_as_mdo_name,
    }
}

/// Complete vocabulary of 1C configuration metadata collections.
pub const ALL: &[MdoCollectionInfo] = &[
    // MdoType-backed collections.
    mdo_entry(MdoType::Catalog, "Catalogs", "Справочники", true),
    mdo_entry(MdoType::Document, "Documents", "Документы", true),
    mdo_entry(MdoType::InformationRegister, "InformationRegisters", "РегистрыСведений", true),
    mdo_entry(MdoType::AccumulationRegister, "AccumulationRegisters", "РегистрыНакопления", true),
    mdo_entry(MdoType::AccountingRegister, "AccountingRegisters", "РегистрыБухгалтерии", true),
    mdo_entry(MdoType::CalculationRegister, "CalculationRegisters", "РегистрыРасчета", true),
    mdo_entry(
        MdoType::ChartOfCharacteristicTypes,
        "ChartsOfCharacteristicTypes",
        "ПланыВидовХарактеристик",
        true,
    ),
    mdo_entry(MdoType::ChartOfAccounts, "ChartsOfAccounts", "ПланыСчетов", true),
    mdo_entry(
        MdoType::ChartOfCalculationTypes,
        "ChartsOfCalculationTypes",
        "ПланыВидовРасчета",
        true,
    ),
    mdo_entry(MdoType::BusinessProcess, "BusinessProcesses", "БизнесПроцессы", true),
    mdo_entry(MdoType::Task, "Tasks", "Задачи", true),
    mdo_entry(MdoType::Enum, "Enums", "Перечисления", true),
    mdo_entry(MdoType::ExchangePlan, "ExchangePlans", "ПланыОбмена", true),
    mdo_entry(MdoType::ExternalDataSource, "ExternalDataSources", "ВнешниеИсточникиДанных", false),
    mdo_entry(MdoType::Constant, "Constants", "Константы", true),
    mdo_entry(MdoType::DataProcessor, "DataProcessors", "Обработки", false),
    mdo_entry(MdoType::Report, "Reports", "Отчеты", false),
    mdo_entry(MdoType::Queue, "Queues", "Очереди", false),
    mdo_entry(MdoType::PaletteColor, "PaletteColors", "ЦветаПалитры", false),
    mdo_entry(MdoType::ExternalDataProcessor, "ExternalDataProcessors", "ВнешниеОбработки", false),
    mdo_entry(MdoType::ExternalReport, "ExternalReports", "ВнешниеОтчеты", false),
    mdo_entry(MdoType::CommonModule, "CommonModules", "ОбщиеМодули", false),
    mdo_entry(MdoType::EventSubscription, "EventSubscriptions", "ПодпискиНаСобытия", false),
    mdo_entry(MdoType::Subsystem, "Subsystems", "Подсистемы", false),
    mdo_entry(MdoType::Role, "Roles", "Роли", false),
    mdo_entry(MdoType::ScheduledJob, "ScheduledJobs", "РегламентныеЗадания", false),
    // Configuration collections without a dedicated MdoType variant.
    entry("DocumentJournals", "DocumentJournal", "ЖурналДокументов", "ЖурналыДокументов", true),
    entry("FilterCriteria", "FilterCriterion", "КритерийОтбора", "КритерииОтбора", true),
    entry("Languages", "Language", "Язык", "Языки", false),
    entry("StyleItems", "StyleItem", "ЭлементСтиля", "ЭлементыСтиля", false),
    entry("Styles", "Style", "Стиль", "Стили", false),
    entry("CommonPictures", "CommonPicture", "ОбщаяКартинка", "ОбщиеКартинки", false),
    entry("SessionParameters", "SessionParameter", "ПараметрСеанса", "ПараметрыСеанса", false),
    entry("CommonTemplates", "CommonTemplate", "ОбщийМакет", "ОбщиеМакеты", false),
    entry("CommonAttributes", "CommonAttribute", "ОбщийРеквизит", "ОбщиеРеквизиты", false),
    entry("XDTOPackages", "XDTOPackage", "ПакетXDTO", "ПакетыXDTO", false),
    entry("WebServices", "WebService", "WebСервис", "WebСервисы", false),
    entry("HTTPServices", "HTTPService", "HTTPСервис", "HTTPСервисы", false),
    entry(
        "IntegrationServices",
        "IntegrationService",
        "СервисИнтеграции",
        "СервисыИнтеграции",
        false,
    ),
    entry("SettingsStorages", "SettingsStorage", "ХранилищеНастроек", "ХранилищаНастроек", false),
    entry(
        "FunctionalOptions",
        "FunctionalOption",
        "ФункциональнаяОпция",
        "ФункциональныеОпции",
        false,
    ),
    entry(
        "FunctionalOptionsParameters",
        "FunctionalOptionsParameter",
        "ПараметрФункциональныхОпций",
        "ПараметрыФункциональныхОпций",
        false,
    ),
    entry("DefinedTypes", "DefinedType", "ОпределяемыйТип", "ОпределяемыеТипы", false),
    entry("Bots", "Bot", "Бот", "Боты", false),
    entry("CommonCommands", "CommonCommand", "ОбщаяКоманда", "ОбщиеКоманды", false),
    entry("CommandGroups", "CommandGroup", "ГруппаКоманд", "ГруппыКоманд", false),
    entry("CommonForms", "CommonForm", "ОбщаяФорма", "ОбщиеФормы", false),
    entry(
        "DocumentNumerators",
        "DocumentNumerator",
        "НумераторДокументов",
        "НумераторыДокументов",
        false,
    ),
    entry("Sequences", "Sequence", "Последовательность", "Последовательности", false),
    entry("WSReferences", "WSReference", "WSСсылка", "WSСсылки", false),
    entry("Interfaces", "Interface", "Интерфейс", "Интерфейсы", false),
];

/// Collections without an [`MdoType`] whose objects still have a listing of their own.
const LISTED_ELSEWHERE: &[&str] = &[
    "WebServices",
    "HTTPServices",
    "IntegrationServices",
    "DefinedTypes",
    "CommonPictures",
    "CommonCommands",
    "FunctionalOptions",
];

/// The collection stored in `dir_name`, when nothing but the file names in that directory
/// tells which objects it has. A search by name and a rename must read these too, or they
/// answer as if the configuration had no such object.
pub fn listed_by_file_names(dir_name: &str) -> Option<&'static MdoCollectionInfo> {
    by_plural_name(&stdx::unicode::normalize_nfc(dir_name))
        .filter(|info| info.mdo_type.is_none() && !LISTED_ELSEWHERE.contains(&info.xml_dir))
}

/// Canonical vocabulary entry for an [`MdoType`].
pub fn for_mdo_type(mdo_type: MdoType) -> &'static MdoCollectionInfo {
    let idx = match mdo_type {
        MdoType::Catalog => 0,
        MdoType::Document => 1,
        MdoType::InformationRegister => 2,
        MdoType::AccumulationRegister => 3,
        MdoType::AccountingRegister => 4,
        MdoType::CalculationRegister => 5,
        MdoType::ChartOfCharacteristicTypes => 6,
        MdoType::ChartOfAccounts => 7,
        MdoType::ChartOfCalculationTypes => 8,
        MdoType::BusinessProcess => 9,
        MdoType::Task => 10,
        MdoType::Enum => 11,
        MdoType::ExchangePlan => 12,
        MdoType::ExternalDataSource => 13,
        MdoType::Constant => 14,
        MdoType::DataProcessor => 15,
        MdoType::Report => 16,
        MdoType::Queue => 17,
        MdoType::PaletteColor => 18,
        MdoType::ExternalDataProcessor => 19,
        MdoType::ExternalReport => 20,
        MdoType::CommonModule => 21,
        MdoType::EventSubscription => 22,
        MdoType::Subsystem => 23,
        MdoType::Role => 24,
        MdoType::ScheduledJob => 25,
    };
    &ALL[idx]
}

/// Look up a collection by its English XML directory name (ASCII case-insensitive).
pub fn by_xml_dir(dir_name: &str) -> Option<&'static MdoCollectionInfo> {
    ALL.iter().find(|info| info.xml_dir.eq_ignore_ascii_case(dir_name))
}

/// Look up a collection by its exact English XML directory name.
pub fn by_xml_dir_exact(dir_name: &str) -> Option<&'static MdoCollectionInfo> {
    ALL.iter().find(|info| info.xml_dir == dir_name)
}

fn canonical_yo_singular(folded: &str) -> &str {
    match folded {
        "отчёт" => "отчет",
        "внешнийотчёт" => "внешнийотчет",
        "планвидоврасчёта" => "планвидоврасчета",
        "регистррасчёта" => "регистррасчета",
        other => other,
    }
}

fn canonical_yo_plural(folded: &str) -> &str {
    match folded {
        "отчёты" => "отчеты",
        "внешниеотчёты" => "внешниеотчеты",
        "планывидоврасчёта" => "планывидоврасчета",
        "регистрырасчёта" => "регистрырасчета",
        other => other,
    }
}

/// Look up a collection by its singular English or Russian name (case-insensitive,
/// accepting legitimate `ё` spellings such as `Отчёт` and `РегистрРасчёта`).
/// Callers that accept surrounding whitespace should trim before calling.
pub fn by_singular_name(name: &str) -> Option<&'static MdoCollectionInfo> {
    let folded = name.fold_lower();
    let canonical = canonical_yo_singular(&folded);
    ALL.iter().find(|info| {
        info.en_singular.eq_ignore_ascii_case(canonical)
            || stdx::case::eq_ignore_case(info.ru_singular, canonical)
    })
}

/// Look up a collection by its plural English or Russian name (case-insensitive,
/// accepting legitimate `ё` spellings such as `Отчёты` and `РегистрыРасчёта`).
/// Callers that accept surrounding whitespace should trim before calling.
pub fn by_plural_name(name: &str) -> Option<&'static MdoCollectionInfo> {
    let folded = name.fold_lower();
    let canonical = canonical_yo_plural(&folded);
    ALL.iter().find(|info| {
        info.xml_dir.eq_ignore_ascii_case(canonical)
            || stdx::case::eq_ignore_case(info.ru_plural, canonical)
    })
}

/// Whether `name` matches any singular or plural spelling of a metadata collection
/// forbidden as an object, attribute, dimension, resource, or tabular-section name.
///
/// Uses strict 1C identifier case-folding without `ё`/`е` equivalence, because the
/// 1C platform treats `ё` as a distinct letter in metadata object names.
pub fn is_forbidden_metadata_name(name: &str) -> bool {
    ALL.iter().filter(|info| info.forbidden_as_mdo_name).any(|info| {
        info.en_singular.eq_ignore_ascii_case(name)
            || info.xml_dir.eq_ignore_ascii_case(name)
            || stdx::case::eq_ignore_case(info.ru_singular, name)
            || stdx::case::eq_ignore_case(info.ru_plural, name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn for_mdo_type_matches_mdo_type_methods() {
        for &mdo in MdoType::all() {
            let info = for_mdo_type(mdo);
            assert_eq!(info.mdo_type, Some(mdo));
            assert_eq!(info.ru_singular, mdo.russian_name());
            assert_eq!(info.en_singular, mdo.english_name());
            if let Some(plural) = mdo.russian_plural() {
                assert_eq!(info.ru_plural, plural);
            }
        }
        for mdo in [
            MdoType::ExternalDataProcessor,
            MdoType::ExternalReport,
            MdoType::EventSubscription,
            MdoType::Subsystem,
            MdoType::Role,
            MdoType::ScheduledJob,
        ] {
            let info = for_mdo_type(mdo);
            assert_eq!(info.mdo_type, Some(mdo));
            assert_eq!(info.ru_singular, mdo.russian_name());
            assert_eq!(info.en_singular, mdo.english_name());
        }
    }

    #[test]
    fn all_entries_have_unique_keys() {
        let mut dirs = HashSet::new();
        let mut en = HashSet::new();
        let mut ru_s = HashSet::new();
        let mut ru_p = HashSet::new();
        for info in ALL {
            assert!(dirs.insert(info.xml_dir.fold_lower()), "dup xml_dir: {}", info.xml_dir);
            assert!(en.insert(info.en_singular.fold_lower()), "dup en: {}", info.en_singular);
            assert!(ru_s.insert(info.ru_singular.fold_lower()), "dup ru_s: {}", info.ru_singular);
            assert!(ru_p.insert(info.ru_plural.fold_lower()), "dup ru_p: {}", info.ru_plural);
        }
    }

    #[test]
    fn a_collection_is_listed_by_file_names_only_without_a_listing_of_its_own() {
        for dir in ["StyleItems", "styleitems", "ЭлементыСтиля", "Интерфеи\u{306}сы"]
        {
            assert!(listed_by_file_names(dir).is_some(), "{dir}");
        }
        for dir in LISTED_ELSEWHERE.iter().chain(&["Catalogs", "Roles", "StyleItem", "Forms"]) {
            assert!(listed_by_file_names(dir).is_none(), "{dir}");
        }
        for dir in LISTED_ELSEWHERE {
            assert!(by_xml_dir_exact(dir).is_some(), "{dir}");
        }
    }

    #[test]
    fn lookup_helpers_cover_yo_and_forbidden_names() {
        assert_eq!(by_singular_name("Отчёт").map(|e| e.xml_dir), Some("Reports"));
        assert_eq!(
            by_plural_name("РегистрыРасчёта").map(|e| e.xml_dir),
            Some("CalculationRegisters")
        );
        assert!(is_forbidden_metadata_name("Справочник"));
        assert!(is_forbidden_metadata_name("ЖурналыДокументов"));
        assert!(is_forbidden_metadata_name("FilterCriteria"));
        assert!(!is_forbidden_metadata_name("ОбщийМодуль"));
        assert!(!is_forbidden_metadata_name("МойСправочник"));
    }
}
