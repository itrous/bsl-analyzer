//! Single source of truth for 1C:Enterprise metadata collection names:
//! Designer/EDT XML directory names, English/Russian singular and plural names,
//! and their link to [`MdoType`].

use crate::MdoType;
use stdx::case::CaseExt;

/// Typed identity of every 1C configuration metadata collection in [`ALL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionKind {
    Mdo(MdoType),
    DocumentJournal,
    FilterCriterion,
    Language,
    StyleItem,
    Style,
    CommonPicture,
    SessionParameter,
    CommonTemplate,
    CommonAttribute,
    XdtoPackage,
    WebService,
    HttpService,
    IntegrationService,
    SettingsStorage,
    FunctionalOption,
    FunctionalOptionsParameter,
    DefinedType,
    Bot,
    CommonCommand,
    CommandGroup,
    CommonForm,
    DocumentNumerator,
    Sequence,
    WsReference,
    Interface,
}

/// Canonical vocabulary entry for one 1C metadata collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdoCollectionInfo {
    pub kind: CollectionKind,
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
        kind: CollectionKind::Mdo(mdo),
        xml_dir,
        en_singular: mdo.english_name(),
        ru_singular: mdo.russian_name(),
        ru_plural,
        mdo_type: Some(mdo),
        forbidden_as_mdo_name,
    }
}

const fn entry(
    kind: CollectionKind,
    xml_dir: &'static str,
    en_singular: &'static str,
    ru_singular: &'static str,
    ru_plural: &'static str,
    forbidden_as_mdo_name: bool,
) -> MdoCollectionInfo {
    MdoCollectionInfo {
        kind,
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
    entry(
        CollectionKind::DocumentJournal,
        "DocumentJournals",
        "DocumentJournal",
        "ЖурналДокументов",
        "ЖурналыДокументов",
        true,
    ),
    entry(
        CollectionKind::FilterCriterion,
        "FilterCriteria",
        "FilterCriterion",
        "КритерийОтбора",
        "КритерииОтбора",
        true,
    ),
    entry(CollectionKind::Language, "Languages", "Language", "Язык", "Языки", false),
    entry(
        CollectionKind::StyleItem,
        "StyleItems",
        "StyleItem",
        "ЭлементСтиля",
        "ЭлементыСтиля",
        false,
    ),
    entry(CollectionKind::Style, "Styles", "Style", "Стиль", "Стили", false),
    entry(
        CollectionKind::CommonPicture,
        "CommonPictures",
        "CommonPicture",
        "ОбщаяКартинка",
        "ОбщиеКартинки",
        false,
    ),
    entry(
        CollectionKind::SessionParameter,
        "SessionParameters",
        "SessionParameter",
        "ПараметрСеанса",
        "ПараметрыСеанса",
        false,
    ),
    entry(
        CollectionKind::CommonTemplate,
        "CommonTemplates",
        "CommonTemplate",
        "ОбщийМакет",
        "ОбщиеМакеты",
        false,
    ),
    entry(
        CollectionKind::CommonAttribute,
        "CommonAttributes",
        "CommonAttribute",
        "ОбщийРеквизит",
        "ОбщиеРеквизиты",
        false,
    ),
    entry(
        CollectionKind::XdtoPackage,
        "XDTOPackages",
        "XDTOPackage",
        "ПакетXDTO",
        "ПакетыXDTO",
        false,
    ),
    entry(
        CollectionKind::WebService,
        "WebServices",
        "WebService",
        "WebСервис",
        "WebСервисы",
        false,
    ),
    entry(
        CollectionKind::HttpService,
        "HTTPServices",
        "HTTPService",
        "HTTPСервис",
        "HTTPСервисы",
        false,
    ),
    entry(
        CollectionKind::IntegrationService,
        "IntegrationServices",
        "IntegrationService",
        "СервисИнтеграции",
        "СервисыИнтеграции",
        false,
    ),
    entry(
        CollectionKind::SettingsStorage,
        "SettingsStorages",
        "SettingsStorage",
        "ХранилищеНастроек",
        "ХранилищаНастроек",
        false,
    ),
    entry(
        CollectionKind::FunctionalOption,
        "FunctionalOptions",
        "FunctionalOption",
        "ФункциональнаяОпция",
        "ФункциональныеОпции",
        false,
    ),
    entry(
        CollectionKind::FunctionalOptionsParameter,
        "FunctionalOptionsParameters",
        "FunctionalOptionsParameter",
        "ПараметрФункциональныхОпций",
        "ПараметрыФункциональныхОпций",
        false,
    ),
    entry(
        CollectionKind::DefinedType,
        "DefinedTypes",
        "DefinedType",
        "ОпределяемыйТип",
        "ОпределяемыеТипы",
        false,
    ),
    entry(CollectionKind::Bot, "Bots", "Bot", "Бот", "Боты", false),
    entry(
        CollectionKind::CommonCommand,
        "CommonCommands",
        "CommonCommand",
        "ОбщаяКоманда",
        "ОбщиеКоманды",
        false,
    ),
    entry(
        CollectionKind::CommandGroup,
        "CommandGroups",
        "CommandGroup",
        "ГруппаКоманд",
        "ГруппыКоманд",
        false,
    ),
    entry(
        CollectionKind::CommonForm,
        "CommonForms",
        "CommonForm",
        "ОбщаяФорма",
        "ОбщиеФормы",
        false,
    ),
    entry(
        CollectionKind::DocumentNumerator,
        "DocumentNumerators",
        "DocumentNumerator",
        "НумераторДокументов",
        "НумераторыДокументов",
        false,
    ),
    entry(
        CollectionKind::Sequence,
        "Sequences",
        "Sequence",
        "Последовательность",
        "Последовательности",
        false,
    ),
    entry(
        CollectionKind::WsReference,
        "WSReferences",
        "WSReference",
        "WSСсылка",
        "WSСсылки",
        false,
    ),
    entry(CollectionKind::Interface, "Interfaces", "Interface", "Интерфейс", "Интерфейсы", false),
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
pub const fn for_mdo_type(mdo_type: MdoType) -> &'static MdoCollectionInfo {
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

/// Canonical vocabulary entry for any [`CollectionKind`].
pub const fn for_kind(kind: CollectionKind) -> &'static MdoCollectionInfo {
    match kind {
        CollectionKind::Mdo(mdo) => for_mdo_type(mdo),
        CollectionKind::DocumentJournal => &ALL[26],
        CollectionKind::FilterCriterion => &ALL[27],
        CollectionKind::Language => &ALL[28],
        CollectionKind::StyleItem => &ALL[29],
        CollectionKind::Style => &ALL[30],
        CollectionKind::CommonPicture => &ALL[31],
        CollectionKind::SessionParameter => &ALL[32],
        CollectionKind::CommonTemplate => &ALL[33],
        CollectionKind::CommonAttribute => &ALL[34],
        CollectionKind::XdtoPackage => &ALL[35],
        CollectionKind::WebService => &ALL[36],
        CollectionKind::HttpService => &ALL[37],
        CollectionKind::IntegrationService => &ALL[38],
        CollectionKind::SettingsStorage => &ALL[39],
        CollectionKind::FunctionalOption => &ALL[40],
        CollectionKind::FunctionalOptionsParameter => &ALL[41],
        CollectionKind::DefinedType => &ALL[42],
        CollectionKind::Bot => &ALL[43],
        CollectionKind::CommonCommand => &ALL[44],
        CollectionKind::CommandGroup => &ALL[45],
        CollectionKind::CommonForm => &ALL[46],
        CollectionKind::DocumentNumerator => &ALL[47],
        CollectionKind::Sequence => &ALL[48],
        CollectionKind::WsReference => &ALL[49],
        CollectionKind::Interface => &ALL[50],
    }
}

/// Look up a collection by its English XML directory name (ASCII case-insensitive).
pub fn by_xml_dir(dir_name: &str) -> Option<&'static MdoCollectionInfo> {
    ALL.iter().find(|info| info.xml_dir.eq_ignore_ascii_case(dir_name))
}

/// All directory names (canonical English plus Russian aliases, including `ё`/NFD variants)
/// recognized on disk for `english` collection directory.
pub fn collection_dir_aliases(english: &str) -> Vec<String> {
    let mut out = vec![english.to_owned()];
    let aliases = crate::source_layout::russian_collection_aliases(english);
    if !aliases.is_empty() {
        out.extend(aliases.iter().map(|&s| s.to_owned()));
    } else if let Some(info) = by_xml_dir(english) {
        out.push(info.ru_plural.to_owned());
    }
    let extra_nfd: Vec<String> = out
        .iter()
        .skip(1)
        .filter_map(|alias| {
            let nfd = alias
                .replace('й', "и\u{0306}")
                .replace('Й', "И\u{0306}")
                .replace('ё', "е\u{0308}")
                .replace('Ё', "Е\u{0308}");
            (nfd != *alias && !out.contains(&nfd)).then_some(nfd)
        })
        .collect();
    out.extend(extra_nfd);
    out
}

/// All authoritative plural collection directory names and bilingual aliases owned by
/// `bsl-metadata` (`ALL` English XML dirs + Russian plurals, `ё`/combining-mark aliases,
/// and calculation-register `Recalculations` directories).
pub fn all_collection_dir_names() -> impl Iterator<Item = &'static str> {
    ALL.iter()
        .flat_map(|info| [info.xml_dir, info.ru_plural])
        .chain(crate::source_layout::all_collection_alias_names())
        .chain(crate::module_path::RECALCULATION_DIR_NAMES.iter().copied())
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

/// Look up a collection by any singular or plural English or Russian name
/// (case-insensitive, accepting legitimate `ё` spellings).
pub fn by_any_name(name: &str) -> Option<&'static MdoCollectionInfo> {
    by_singular_name(name).or_else(|| by_plural_name(name))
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
    fn for_kind_round_trips_every_entry_in_all() {
        for info in ALL {
            assert_eq!(for_kind(info.kind), info);
        }
    }

    #[test]
    fn lookup_helpers_cover_yo_and_forbidden_names() {
        assert_eq!(by_singular_name("Отчёт").map(|e| e.xml_dir), Some("Reports"));
        assert_eq!(
            by_plural_name("РегистрыРасчёта").map(|e| e.xml_dir),
            Some("CalculationRegisters")
        );
        assert_eq!(by_any_name("HTTPСервис").map(|e| e.kind), Some(CollectionKind::HttpService));
        assert_eq!(by_any_name("HTTPServices").map(|e| e.kind), Some(CollectionKind::HttpService));
        assert_eq!(by_any_name("Роли").map(|e| e.kind), Some(CollectionKind::Mdo(MdoType::Role)));
        assert_eq!(collection_dir_aliases("Roles"), vec!["Roles", "Роли"]);
        assert_eq!(
            collection_dir_aliases("ExternalDataProcessors"),
            vec!["ExternalDataProcessors", "ВнешниеОбработки"]
        );
        assert_eq!(
            collection_dir_aliases("ExternalReports"),
            vec!["ExternalReports", "ВнешниеОтчеты", "ВнешниеОтчёты", "ВнешниеОтче\u{0308}ты"]
        );
        let nfd_dir = "Интерфеи\u{0306}сы";
        let info = listed_by_file_names(nfd_dir).unwrap();
        assert!(collection_dir_aliases(info.xml_dir).iter().any(|a| a == nfd_dir));
        assert!(is_forbidden_metadata_name("Справочник"));
        assert!(is_forbidden_metadata_name("ЖурналыДокументов"));
        assert!(is_forbidden_metadata_name("FilterCriteria"));
        assert!(!is_forbidden_metadata_name("ОбщийМодуль"));
        assert!(!is_forbidden_metadata_name("МойСправочник"));
    }
}
