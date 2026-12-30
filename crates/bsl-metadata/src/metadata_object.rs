use bsl_platform::{standard_attributes_for, MdoTemplateKind, ObjectView, StandardKind};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::OnceLock;
use stdx::case::CaseExt;
use uuid::Uuid;

pub type Name = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MdoType {
    Catalog,
    Document,
    InformationRegister,
    AccumulationRegister,
    AccountingRegister,
    CalculationRegister,
    ChartOfCharacteristicTypes,
    ChartOfAccounts,
    ChartOfCalculationTypes,
    BusinessProcess,
    Task,
    Enum,
    ExchangePlan,
    ExternalDataSource,
    Constant,
    DataProcessor,
    Report,
    Queue,
    PaletteColor,
    /// An external data processor (`ВнешняяОбработка`): an EPF export analyzed as
    /// its own source root. Like the reference-less kinds below it never surfaces
    /// in [`MdoType::all`] or as a manager collection — `ВнешниеОбработки` is the
    /// platform's own manager (`Создать`, `Подключить`), not a collection of
    /// named objects — but unlike them it is a data-bearing object with
    /// attributes, tabular sections, forms and an object type of its own.
    ExternalDataProcessor,
    /// An external report (`ВнешнийОтчет`): the ERF counterpart of
    /// [`MdoType::ExternalDataProcessor`].
    ExternalReport,
    CommonModule,
    /// An event subscription (`ПодпискаНаСобытие`). Unlike the data-bearing objects
    /// above it has no manager, ref type, or attributes — it only binds a platform
    /// event to a handler method. It is deliberately excluded from [`MdoType::all`]
    /// so it never surfaces in metadata-object enumeration/completion, and every
    /// type-facing mapping (manager prefix, `MetadataKind`) yields `None` for it.
    EventSubscription,
    /// A subsystem (`Подсистема`) — an organisational container listing member objects
    /// and child subsystems. Like [`MdoType::EventSubscription`] it is not a data-bearing,
    /// manager-backed type: it is excluded from [`MdoType::all`] and every type-facing
    /// mapping yields `None`. It exists so the call graph can carry subsystem-membership
    /// edges to a subsystem node.
    Subsystem,
    /// A role (`Роль`) — an access-rights container listing the metadata objects it grants
    /// rights on, optionally with row-level-security restriction conditions. Like
    /// [`MdoType::EventSubscription`] / [`MdoType::Subsystem`] it is not a data-bearing,
    /// manager-backed type: it is excluded from [`MdoType::all`] and every type-facing
    /// mapping yields `None`. It exists so the call graph can carry role → object reference
    /// edges to a role node.
    Role,
    /// A scheduled job (`РегламентноеЗадание`) — binds a schedule to an exported common-module
    /// handler method. Like [`MdoType::EventSubscription`] it is excluded from [`MdoType::all`]
    /// and carries no manager/ref type; it exists so the call graph can carry `scheduled_job`
    /// edges from the job to its handler.
    ScheduledJob,
}

impl FromStr for MdoType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.fold_lower().as_str() {
            "справочник" | "catalog" => Ok(Self::Catalog),
            "документ" | "document" => Ok(Self::Document),
            "регистрсведений" | "informationregister" => {
                Ok(Self::InformationRegister)
            }
            "регистрнакопления" | "accumulationregister" => {
                Ok(Self::AccumulationRegister)
            }
            "регистрбухгалтерии" | "accountingregister" => {
                Ok(Self::AccountingRegister)
            }
            "регистррасчета" | "регистррасчёта" | "calculationregister" => {
                Ok(Self::CalculationRegister)
            }
            "планвидовхарактеристик" | "chartofcharacteristictypes" => {
                Ok(Self::ChartOfCharacteristicTypes)
            }
            "плансчетов" | "chartofaccounts" => Ok(Self::ChartOfAccounts),
            "планвидоврасчета" | "планвидоврасчёта" | "chartofcalculationtypes" => {
                Ok(Self::ChartOfCalculationTypes)
            }
            "бизнеспроцесс" | "businessprocess" => Ok(Self::BusinessProcess),
            "задача" | "task" => Ok(Self::Task),
            "перечисление" | "enum" => Ok(Self::Enum),
            "планобмена" | "exchangeplan" => Ok(Self::ExchangePlan),
            "внешнийисточникданных" | "externaldatasource" => {
                Ok(Self::ExternalDataSource)
            }
            "константа" | "constant" => Ok(Self::Constant),
            "обработка" | "dataprocessor" => Ok(Self::DataProcessor),
            "внешняяобработка" | "externaldataprocessor" => {
                Ok(Self::ExternalDataProcessor)
            }
            "внешнийотчет" | "внешнийотчёт" | "externalreport" => {
                Ok(Self::ExternalReport)
            }
            "отчет" | "отчёт" | "report" => Ok(Self::Report),
            "очередь" | "queue" => Ok(Self::Queue),
            "цветпалитры" | "palettecolor" => Ok(Self::PaletteColor),
            "общиймодуль" | "commonmodule" => Ok(Self::CommonModule),
            "подписканасобытие" | "eventsubscription" => {
                Ok(Self::EventSubscription)
            }
            "подсистема" | "subsystem" => Ok(Self::Subsystem),
            "роль" | "role" => Ok(Self::Role),
            "регламентноезадание" | "scheduledjob" => Ok(Self::ScheduledJob),
            _ => match Self::from_plural(s) {
                Some(singular) => Err(format!(
                    "Unknown MDO type: {s}. Did you mean '{}' (or '{}')?",
                    singular.russian_name(),
                    singular.english_name()
                )),
                None => Err(format!("Unknown MDO type: {s}")),
            },
        }
    }
}

impl MdoType {
    /// Whether this kind is a register (its objects live in `Configuration`'s
    /// register list, resolved by `find_register_by_type_and_name`, not the
    /// metadata-object list).
    pub fn is_register(&self) -> bool {
        matches!(
            self,
            Self::InformationRegister
                | Self::AccumulationRegister
                | Self::AccountingRegister
                | Self::CalculationRegister
        )
    }

    pub fn russian_name(&self) -> &'static str {
        match self {
            Self::Catalog => "Справочник",
            Self::Document => "Документ",
            Self::InformationRegister => "РегистрСведений",
            Self::AccumulationRegister => "РегистрНакопления",
            Self::AccountingRegister => "РегистрБухгалтерии",
            Self::CalculationRegister => "РегистрРасчета",
            Self::ChartOfCharacteristicTypes => "ПланВидовХарактеристик",
            Self::ChartOfAccounts => "ПланСчетов",
            Self::ChartOfCalculationTypes => "ПланВидовРасчета",
            Self::BusinessProcess => "БизнесПроцесс",
            Self::Task => "Задача",
            Self::Enum => "Перечисление",
            Self::ExchangePlan => "ПланОбмена",
            Self::ExternalDataSource => "ВнешнийИсточникДанных",
            Self::Constant => "Константа",
            Self::DataProcessor => "Обработка",
            Self::Report => "Отчет",
            Self::Queue => "Очередь",
            Self::PaletteColor => "ЦветПалитры",
            Self::ExternalDataProcessor => "ВнешняяОбработка",
            Self::ExternalReport => "ВнешнийОтчет",
            Self::CommonModule => "ОбщийМодуль",
            Self::EventSubscription => "ПодпискаНаСобытие",
            Self::Subsystem => "Подсистема",
            Self::Role => "Роль",
            Self::ScheduledJob => "РегламентноеЗадание",
        }
    }

    pub fn english_name(&self) -> &'static str {
        match self {
            Self::Catalog => "Catalog",
            Self::Document => "Document",
            Self::InformationRegister => "InformationRegister",
            Self::AccumulationRegister => "AccumulationRegister",
            Self::AccountingRegister => "AccountingRegister",
            Self::CalculationRegister => "CalculationRegister",
            Self::ChartOfCharacteristicTypes => "ChartOfCharacteristicTypes",
            Self::ChartOfAccounts => "ChartOfAccounts",
            Self::ChartOfCalculationTypes => "ChartOfCalculationTypes",
            Self::BusinessProcess => "BusinessProcess",
            Self::Task => "Task",
            Self::Enum => "Enum",
            Self::ExchangePlan => "ExchangePlan",
            Self::ExternalDataSource => "ExternalDataSource",
            Self::Constant => "Constant",
            Self::DataProcessor => "DataProcessor",
            Self::Report => "Report",
            Self::Queue => "Queue",
            Self::PaletteColor => "PaletteColor",
            Self::ExternalDataProcessor => "ExternalDataProcessor",
            Self::ExternalReport => "ExternalReport",
            Self::CommonModule => "CommonModule",
            Self::EventSubscription => "EventSubscription",
            Self::Subsystem => "Subsystem",
            Self::Role => "Role",
            Self::ScheduledJob => "ScheduledJob",
        }
    }

    /// The Russian collection name a manager-backed object is addressed through
    /// (`Справочники.Товары`). `None` for the kinds that own no manager module
    /// and therefore have no collection — they are named directly.
    ///
    /// The inverse of [`Self::from_plural`], which also accepts the English
    /// spellings; this one canonicalises to Russian, so a diagnostic naming a
    /// receiver reads the same however the source spelled it.
    pub fn russian_plural(&self) -> Option<&'static str> {
        Some(match self {
            Self::Catalog => "Справочники",
            Self::Document => "Документы",
            Self::InformationRegister => "РегистрыСведений",
            Self::AccumulationRegister => "РегистрыНакопления",
            Self::AccountingRegister => "РегистрыБухгалтерии",
            Self::CalculationRegister => "РегистрыРасчета",
            Self::ChartOfCharacteristicTypes => "ПланыВидовХарактеристик",
            Self::ChartOfAccounts => "ПланыСчетов",
            Self::ChartOfCalculationTypes => "ПланыВидовРасчета",
            Self::BusinessProcess => "БизнесПроцессы",
            Self::Task => "Задачи",
            Self::Enum => "Перечисления",
            Self::ExchangePlan => "ПланыОбмена",
            Self::ExternalDataSource => "ВнешниеИсточникиДанных",
            Self::Constant => "Константы",
            Self::DataProcessor => "Обработки",
            Self::Report => "Отчеты",
            Self::Queue => "Очереди",
            Self::PaletteColor
            | Self::ExternalDataProcessor
            | Self::ExternalReport
            | Self::CommonModule
            | Self::EventSubscription
            | Self::Subsystem
            | Self::Role
            | Self::ScheduledJob => return None,
        })
    }

    pub fn is_russian_keyword(&self, keyword: &str) -> bool {
        let keyword_lower = keyword.fold_lower();
        let russian_lower = self.russian_name().fold_lower();
        keyword_lower == russian_lower
    }

    pub fn all() -> &'static [MdoType] {
        &[
            Self::Catalog,
            Self::Document,
            Self::InformationRegister,
            Self::AccumulationRegister,
            Self::AccountingRegister,
            Self::CalculationRegister,
            Self::ChartOfCharacteristicTypes,
            Self::ChartOfAccounts,
            Self::ChartOfCalculationTypes,
            Self::BusinessProcess,
            Self::Task,
            Self::Enum,
            Self::ExchangePlan,
            Self::ExternalDataSource,
            Self::Constant,
            Self::DataProcessor,
            Self::Report,
            Self::Queue,
            Self::PaletteColor,
            Self::CommonModule,
        ]
    }

    pub fn from_plural(s: &str) -> Option<Self> {
        match s.fold_lower().as_str() {
            "документы" | "documents" => Some(Self::Document),
            "справочники" | "catalogs" => Some(Self::Catalog),
            "регистрысведений" | "informationregisters" => {
                Some(Self::InformationRegister)
            }
            "регистрынакопления" | "accumulationregisters" => {
                Some(Self::AccumulationRegister)
            }
            "регистрыбухгалтерии" | "accountingregisters" => {
                Some(Self::AccountingRegister)
            }
            "регистрырасчета" | "calculationregisters" => {
                Some(Self::CalculationRegister)
            }
            "планывидовхарактеристик" | "chartsofcharacteristictypes" => {
                Some(Self::ChartOfCharacteristicTypes)
            }
            "планысчетов" | "chartsofaccounts" => Some(Self::ChartOfAccounts),
            "планывидоврасчета" | "chartsofcalculationtypes" => {
                Some(Self::ChartOfCalculationTypes)
            }
            "бизнеспроцессы" | "businessprocesses" => Some(Self::BusinessProcess),
            "задачи" | "tasks" => Some(Self::Task),
            "перечисления" | "enums" => Some(Self::Enum),
            "планыобмена" | "exchangeplans" => Some(Self::ExchangePlan),
            "внешниеисточникиданных" | "externaldatasources" => {
                Some(Self::ExternalDataSource)
            }
            "константы" | "constants" => Some(Self::Constant),
            "обработки" | "dataprocessors" => Some(Self::DataProcessor),
            "отчеты" | "отчёты" | "reports" => Some(Self::Report),
            "очереди" | "queues" => Some(Self::Queue),
            "цветапалитры" | "palettecolors" => Some(Self::PaletteColor),
            "общиемодули" | "commonmodules" => Some(Self::CommonModule),
            _ => None,
        }
    }

    pub fn hbk_global_property(self) -> Option<&'static bsl_platform::PlatformProperty> {
        static HBK_MAP: OnceLock<
            rustc_hash::FxHashMap<MdoType, &'static bsl_platform::PlatformProperty>,
        > = OnceLock::new();
        HBK_MAP
            .get_or_init(|| {
                let mut m: rustc_hash::FxHashMap<MdoType, &'static bsl_platform::PlatformProperty> =
                    rustc_hash::FxHashMap::default();
                let data: &'static bsl_platform::PlatformDataInner =
                    bsl_platform::PlatformDataInner::instance();
                for prop in data.all_global_properties() {
                    let Some(t) = MdoType::from_plural(prop.name.as_str())
                        .or_else(|| MdoType::from_plural(prop.english_name.as_str()))
                    else {
                        continue;
                    };
                    m.insert(t, prop);
                }
                m
            })
            .get(&self)
            .copied()
    }

    pub fn manager_type_prefix(&self) -> Option<&'static str> {
        match self {
            Self::Catalog => Some("CatalogManager"),
            Self::Document => Some("DocumentManager"),
            Self::InformationRegister => Some("InformationRegisterManager"),
            Self::AccumulationRegister => Some("AccumulationRegisterManager"),
            Self::AccountingRegister => Some("AccountingRegisterManager"),
            Self::CalculationRegister => Some("CalculationRegisterManager"),
            Self::ChartOfCharacteristicTypes => Some("ChartOfCharacteristicTypesManager"),
            Self::ChartOfAccounts => Some("ChartOfAccountsManager"),
            Self::ChartOfCalculationTypes => Some("ChartOfCalculationTypesManager"),
            Self::BusinessProcess => Some("BusinessProcessManager"),
            Self::Task => Some("TaskManager"),
            Self::Enum => Some("EnumManager"),
            Self::ExchangePlan => Some("ExchangePlanManager"),
            Self::ExternalDataSource => Some("ExternalDataSourceManager"),
            Self::Constant => Some("ConstantManager"),
            Self::DataProcessor => Some("DataProcessorManager"),
            Self::Report => Some("ReportManager"),
            Self::Queue => Some("QueueManager"),
            Self::PaletteColor
            | Self::ExternalDataProcessor
            | Self::ExternalReport
            | Self::CommonModule
            | Self::EventSubscription
            | Self::Subsystem
            | Self::Role
            | Self::ScheduledJob => None,
        }
    }

    pub fn manager_type_prefix_ru(&self) -> Option<&'static str> {
        match self {
            Self::Catalog => Some("СправочникМенеджер"),
            Self::Document => Some("ДокументМенеджер"),
            Self::InformationRegister => Some("РегистрСведенийМенеджер"),
            Self::AccumulationRegister => Some("РегистрНакопленияМенеджер"),
            Self::AccountingRegister => Some("РегистрБухгалтерииМенеджер"),
            Self::CalculationRegister => Some("РегистрРасчетаМенеджер"),
            Self::ChartOfCharacteristicTypes => Some("ПланВидовХарактеристикМенеджер"),
            Self::ChartOfAccounts => Some("ПланСчетовМенеджер"),
            Self::ChartOfCalculationTypes => Some("ПланВидовРасчетаМенеджер"),
            Self::BusinessProcess => Some("БизнесПроцессМенеджер"),
            Self::Task => Some("ЗадачаМенеджер"),
            Self::Enum => Some("ПеречислениеМенеджер"),
            Self::ExchangePlan => Some("ПланОбменаМенеджер"),
            Self::ExternalDataSource => Some("ВнешнийИсточникДанныхМенеджер"),
            Self::Constant => Some("КонстантаМенеджер"),
            Self::DataProcessor => Some("ОбработкаМенеджер"),
            Self::Report => Some("ОтчетМенеджер"),
            Self::Queue => Some("ОчередьМенеджер"),
            Self::PaletteColor
            | Self::ExternalDataProcessor
            | Self::ExternalReport
            | Self::CommonModule
            | Self::EventSubscription
            | Self::Subsystem
            | Self::Role
            | Self::ScheduledJob => None,
        }
    }

    /// Russian object-type prefix (`СправочникОбъект`, `ОтчетОбъект`, …) for metadata kinds
    /// that have an object type.
    pub fn object_type_prefix_ru(&self) -> Option<&'static str> {
        match self {
            Self::Catalog => Some("СправочникОбъект"),
            Self::Document => Some("ДокументОбъект"),
            Self::Report => Some("ОтчетОбъект"),
            Self::DataProcessor => Some("ОбработкаОбъект"),
            Self::Task => Some("ЗадачаОбъект"),
            Self::BusinessProcess => Some("БизнесПроцессОбъект"),
            Self::ExchangePlan => Some("ПланОбменаОбъект"),
            Self::ChartOfAccounts => Some("ПланСчетовОбъект"),
            Self::ChartOfCharacteristicTypes => Some("ПланВидовХарактеристикОбъект"),
            Self::ChartOfCalculationTypes => Some("ПланВидовРасчетаОбъект"),
            Self::ExternalDataProcessor => Some("ВнешняяОбработкаОбъект"),
            Self::ExternalReport => Some("ВнешнийОтчетОбъект"),
            Self::InformationRegister
            | Self::AccumulationRegister
            | Self::AccountingRegister
            | Self::CalculationRegister
            | Self::Enum
            | Self::ExternalDataSource
            | Self::Constant
            | Self::Queue
            | Self::PaletteColor
            | Self::CommonModule
            | Self::EventSubscription
            | Self::Subsystem
            | Self::Role
            | Self::ScheduledJob => None,
        }
    }

    /// Inverse of [`Self::object_type_prefix_ru`], matched case-insensitively.
    pub fn from_object_type_prefix_ru(prefix: &str) -> Option<Self> {
        const OBJECT_KINDS: &[MdoType] = &[
            MdoType::Catalog,
            MdoType::Document,
            MdoType::Report,
            MdoType::DataProcessor,
            MdoType::Task,
            MdoType::BusinessProcess,
            MdoType::ExchangePlan,
            MdoType::ChartOfAccounts,
            MdoType::ChartOfCharacteristicTypes,
            MdoType::ChartOfCalculationTypes,
            MdoType::ExternalDataProcessor,
            MdoType::ExternalReport,
        ];
        OBJECT_KINDS.iter().copied().find(|mdo| {
            mdo.object_type_prefix_ru()
                .is_some_and(|known| stdx::case::eq_ignore_case(known, prefix))
        })
    }

    pub fn is_plural_form(s: &str) -> bool {
        Self::from_plural(s).is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumValue {
    pub name: String,
    #[serde(default)]
    pub name_en: Option<String>,
    pub uuid: String,
}

impl EnumValue {
    /// Heap bytes owned by this value: its name strings plus the `uuid` text
    /// (stored as a plain `String`, unlike the parsed [`uuid::Uuid`] elsewhere).
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity()
            + self.name_en.as_ref().map_or(0, String::capacity)
            + self.uuid.capacity()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredefinedItem {
    pub name: String,
    #[serde(default)]
    pub name_en: Option<String>,
    pub uuid: String,
}

impl PredefinedItem {
    /// Heap bytes owned by this item: its name strings plus the `uuid` text.
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity()
            + self.name_en.as_ref().map_or(0, String::capacity)
            + self.uuid.capacity()
    }
}

impl MdoType {
    /// Standard-attribute template for any metadata kind that carries platform standard
    /// attributes (including accumulation, accounting and calculation registers).
    pub fn standard_template_kind(self) -> Option<MdoTemplateKind> {
        match self {
            MdoType::Catalog => Some(MdoTemplateKind::Catalog),
            MdoType::Document => Some(MdoTemplateKind::Document),
            MdoType::BusinessProcess => Some(MdoTemplateKind::BusinessProcess),
            MdoType::Task => Some(MdoTemplateKind::Task),
            MdoType::ExchangePlan => Some(MdoTemplateKind::ExchangePlan),
            MdoType::ChartOfCharacteristicTypes => {
                Some(MdoTemplateKind::ChartOfCharacteristicTypes)
            }
            MdoType::ChartOfAccounts => Some(MdoTemplateKind::ChartOfAccounts),
            MdoType::ChartOfCalculationTypes => Some(MdoTemplateKind::ChartOfCalculationTypes),
            MdoType::InformationRegister => Some(MdoTemplateKind::InformationRegister),
            MdoType::AccumulationRegister => Some(MdoTemplateKind::AccumulationRegister),
            MdoType::AccountingRegister => Some(MdoTemplateKind::AccountingRegister),
            MdoType::CalculationRegister => Some(MdoTemplateKind::CalculationRegister),
            _ => None,
        }
    }
}

/// The standard-attribute template an object-family kind's own (object) surface is
/// specified by, or `None` for kinds without such a surface (module kinds, constants,
/// registers without an object, external roots). One mapping serves both parsing the
/// attributes and judging which conditional names the kind declares at all, so the
/// two cannot drift.
pub(crate) fn object_standard_template(mdo_type: MdoType) -> Option<MdoTemplateKind> {
    if matches!(
        mdo_type,
        MdoType::AccumulationRegister | MdoType::AccountingRegister | MdoType::CalculationRegister
    ) {
        return None;
    }
    mdo_type.standard_template_kind()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StandardAttrProps {
    #[serde(default)]
    pub(crate) code_is_numeric: Option<bool>,
    #[serde(default)]
    pub(crate) code_length: Option<u32>,
    #[serde(default)]
    pub(crate) number_is_numeric: Option<bool>,
    #[serde(default)]
    pub(crate) number_length: Option<u32>,
    #[serde(default)]
    pub(crate) hierarchical: Option<bool>,
    #[serde(default)]
    pub(crate) hierarchy_folders_and_items: Option<bool>,
    #[serde(default)]
    pub(crate) check_unique: Option<bool>,
    #[serde(default)]
    pub(crate) code_series: Option<crate::enums::CodeSeries>,
}

impl StandardAttrProps {
    fn apply_overlay(&mut self, overlay: &Self) {
        if overlay.code_is_numeric.is_some() {
            self.code_is_numeric = overlay.code_is_numeric;
        }
        if overlay.code_length.is_some() {
            self.code_length = overlay.code_length;
        }
        if overlay.number_is_numeric.is_some() {
            self.number_is_numeric = overlay.number_is_numeric;
        }
        if overlay.number_length.is_some() {
            self.number_length = overlay.number_length;
        }
        if overlay.hierarchical.is_some() {
            self.hierarchical = overlay.hierarchical;
        }
        if overlay.hierarchy_folders_and_items.is_some() {
            self.hierarchy_folders_and_items = overlay.hierarchy_folders_and_items;
        }
        if overlay.check_unique.is_some() {
            self.check_unique = overlay.check_unique;
        }
        if overlay.code_series.is_some() {
            self.code_series = overlay.code_series;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataObject {
    pub mdo_type: MdoType,
    pub name: String,
    #[serde(default)]
    pub name_en: Option<String>,
    #[serde(default)]
    pub read_properties: crate::read_properties::ObjectReadProperties,
    #[serde(default)]
    pub attributes: Vec<Attribute>,
    #[serde(default)]
    pub tabular_sections: Vec<crate::tabular_section::TabularSection>,
    #[serde(default)]
    pub children: Vec<MetadataObject>,
    #[serde(default)]
    pub enum_values: Vec<EnumValue>,
    #[serde(default)]
    pub predefined_items: Vec<PredefinedItem>,
    /// Some layer of this object (the base or an extension) did not yield a readable
    /// predefined set, so `predefined_items` may miss items that exist.
    #[serde(default)]
    pub predefined_unread: bool,
    /// The base layer's `Ext/Predefined.xml` was read, so an empty `predefined_items`
    /// means the object declares none; without the file the set is not known.
    #[serde(default)]
    pub predefined_read: bool,
    #[serde(default)]
    pub check_unique: bool,
    #[serde(default)]
    pub code_series: crate::enums::CodeSeries,
    #[serde(default)]
    pub constant_type: Option<AttributeType>,
    #[serde(default)]
    pub register_records: Vec<(MdoType, Name)>,
    /// Declared `Проведение` of a document (`Allow` / `Deny`); `None` for other kinds or when
    /// the layer does not state it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posting: Option<crate::DocumentPosting>,
    /// Declared `ЗаписьДвиженийПриПроведении` of a document; `None` for other kinds or when the
    /// layer does not state it. Use [`Self::effective_register_records_writing`] to account for
    /// `posting`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_records_writing: Option<crate::RegisterRecordsWriting>,
    /// `МаксКоличествоСубконто` of a chart of accounts; `None` for every other kind. The
    /// accounting registers kept on the chart expose exactly this many `Субконто<N>` fields.
    #[serde(default)]
    pub max_ext_dimension_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<Uuid>,
    #[serde(default)]
    pub object_belonging: crate::ObjectBelonging,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended_configuration_object: Option<Uuid>,
    /// Fields contributed by common attributes whose composition includes this object. Kept
    /// apart from `attributes` because they are not declared by the object: checks of the
    /// object's own structure must not report them as its members.
    #[serde(default)]
    pub common_attributes: Vec<crate::common_attribute::CommonAttributeField>,
    /// Data separators with `SeparatedDataUse::Independently` whose composition includes
    /// this object. Excluded from separated application views (`common_attributes`), yet
    /// valid bare members of the object's own module in unseparated/privileged sessions.
    #[serde(default)]
    pub independent_separators: Vec<crate::common_attribute::CommonAttributeField>,
    /// Whether a common attribute may apply to this object without being listed in
    /// `common_attributes` (an unreadable `CommonAttributes/*.xml` or `Content` entry). The
    /// object's field set is then not known to be exhaustive.
    #[serde(default)]
    pub common_attributes_open: bool,
    /// Conditional standard attributes whose absence is proven by an explicitly
    /// readable object property. Old serialized metadata defaults to no such proof.
    #[serde(default)]
    pub known_absent_standard_attributes: Vec<String>,
    /// Conditional standard attributes whose property was explicitly supplied but
    /// could not be interpreted. This blocks inheriting an older absence proof.
    #[serde(default)]
    pub unknown_conditional_standard_attributes: Vec<String>,
    /// Effective standard-attribute scalar properties tracked across extension overlays
    /// so partial overrides (e.g. `codeType` without `codeLength` or vice versa) re-derive
    /// the combined standard attribute type accurately.
    #[serde(default)]
    pub(crate) standard_props: StandardAttrProps,
    /// Names of adopted attributes whose EDT declaration omitted `<type>` (and had no
    /// active `<typeExtension>`), so overlaying them preserves the base attribute's type.
    #[serde(default)]
    pub(crate) inherited_type_attributes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribute {
    pub name: String,
    #[serde(default)]
    pub name_en: Option<String>,
    pub attr_type: AttributeType,
}

impl Attribute {
    /// Heap bytes owned by this attribute: its name strings plus its type's own
    /// owned payload.
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity()
            + self.name_en.as_ref().map_or(0, String::capacity)
            + self.attr_type.estimated_heap_size()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandardAttributeKind {
    Code { length: u32 },
    Description { length: u32 },
    Ref,
    DeletionMark,
    IsFolder,
    Owner,
    Parent,
    Predefined,
    PredefinedDataName,

    Number { length: u32 },
    Date,
    Posted,
    Started,
    Completed,
    HeadTask,
    Executed,
    TaskBusinessProcess,
    RoutePoint,

    ThisNode,

    ValueType,

    Order,

    Active,
    LineNumber,
    Recorder,
    Period,
}

impl StandardAttributeKind {
    /// Every standard-attribute kind. The single enumeration the name helpers below
    /// derive from, so they cannot drift from the variant set (a missing entry fails
    /// `standard_attribute_names_cover_every_kind`). Variant payloads are placeholders
    /// — only the discriminant matters for naming.
    pub const ALL: &'static [StandardAttributeKind] = &[
        Self::Code { length: 0 },
        Self::Description { length: 0 },
        Self::Ref,
        Self::DeletionMark,
        Self::IsFolder,
        Self::Owner,
        Self::Parent,
        Self::Predefined,
        Self::PredefinedDataName,
        Self::Number { length: 0 },
        Self::Date,
        Self::Posted,
        Self::Started,
        Self::Completed,
        Self::HeadTask,
        Self::Executed,
        Self::TaskBusinessProcess,
        Self::RoutePoint,
        Self::ThisNode,
        Self::ValueType,
        Self::Order,
        Self::Active,
        Self::LineNumber,
        Self::Recorder,
        Self::Period,
    ];

    pub fn attribute_type(&self, mdo_type: MdoType, object_name: &str) -> AttributeType {
        match self {
            Self::Code { length } => AttributeType::String { length: Some(*length) },
            Self::Description { length } => AttributeType::String { length: Some(*length) },
            Self::Ref => AttributeType::Ref { mdo_type, name: object_name.to_string() },
            Self::DeletionMark => AttributeType::Boolean,
            Self::IsFolder => AttributeType::Boolean,
            Self::Owner => AttributeType::Unknown,
            Self::Parent => AttributeType::Ref { mdo_type, name: object_name.to_string() },
            Self::Predefined => AttributeType::Boolean,
            Self::PredefinedDataName => AttributeType::String { length: None },
            Self::Number { length } => AttributeType::String { length: Some(*length) },
            Self::Date => AttributeType::DateTime,
            Self::Posted => AttributeType::Boolean,
            Self::Started => AttributeType::Boolean,
            Self::Completed => AttributeType::Boolean,
            Self::HeadTask => AttributeType::Unknown,
            Self::Executed => AttributeType::Boolean,
            Self::TaskBusinessProcess => AttributeType::Unknown,
            Self::RoutePoint => AttributeType::Unknown,
            Self::ThisNode => AttributeType::Boolean,
            Self::ValueType => AttributeType::Unknown,
            Self::Order => AttributeType::String { length: None },
            Self::Active => AttributeType::Boolean,
            Self::LineNumber => AttributeType::Number { precision: 10, scale: 0 },
            Self::Recorder => AttributeType::AnyObjectRef { mdo_type: MdoType::Document },
            Self::Period => AttributeType::DateTime,
        }
    }

    fn as_platform_kind(&self) -> StandardKind {
        match self {
            Self::Code { .. } => StandardKind::Code,
            Self::Description { .. } => StandardKind::Description,
            Self::Ref => StandardKind::Ref,
            Self::DeletionMark => StandardKind::DeletionMark,
            Self::IsFolder => StandardKind::IsFolder,
            Self::Owner => StandardKind::Owner,
            Self::Parent => StandardKind::Parent,
            Self::Predefined => StandardKind::Predefined,
            Self::PredefinedDataName => StandardKind::PredefinedDataName,
            Self::Number { .. } => StandardKind::Number,
            Self::Date => StandardKind::Date,
            Self::Posted => StandardKind::Posted,
            Self::Started => StandardKind::Started,
            Self::Completed => StandardKind::Completed,
            Self::HeadTask => StandardKind::HeadTask,
            Self::Executed => StandardKind::Executed,
            Self::TaskBusinessProcess => StandardKind::TaskBusinessProcess,
            Self::RoutePoint => StandardKind::RoutePoint,
            Self::ThisNode => StandardKind::ThisNode,
            Self::ValueType => StandardKind::ValueType,
            Self::Order => StandardKind::Order,
            Self::Active => StandardKind::Active,
            Self::LineNumber => StandardKind::LineNumber,
            Self::Recorder => StandardKind::Recorder,
            Self::Period => StandardKind::Period,
        }
    }

    pub fn russian_name(&self) -> &'static str {
        self.as_platform_kind().russian_name()
    }

    pub fn english_name(&self) -> &'static str {
        self.as_platform_kind().english_name()
    }
}

/// Whether `name` is the name (Russian or English) of a platform standard attribute —
/// one of the fields `add_*_standard_attributes` synthesises onto every object during
/// configuration load. Derived from [`StandardAttributeKind::ALL`], so it is the single
/// source of truth: a consumer that wants only user-declared attributes (the call-graph
/// catalog pass, the SDBL scope builder) filters against this. Case-insensitive.
///
/// Name-based by necessity — the synthesised attributes are merged into the same
/// `attributes` list as user ones with no surviving marker — so a user attribute that
/// happens to be named exactly like a standard one is treated as standard.
pub fn is_standard_attribute_name(name: &str) -> bool {
    // Unicode-aware fold: `eq_ignore_ascii_case` does not fold Cyrillic (С ≠ с), so the
    // Russian names need full lowercasing. The kind names are constant, so fold them
    // once into a set rather than on every call (this is a hot resolution check).
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        StandardAttributeKind::ALL
            .iter()
            .flat_map(|kind| [kind.russian_name().fold_lower(), kind.english_name().fold_lower()])
            .collect()
    });
    names.contains(&name.fold_lower())
}

/// Whether `name` is the Russian or English name of a standard attribute synthesized onto
/// objects of kind `mdo_type` (both platform-template attributes and kind-specific synthesized
/// ones such as `Вид`/`Забалансовый` on `ChartOfAccounts`). Case-insensitive.
pub fn is_standard_attribute_for(mdo_type: MdoType, name: &str) -> bool {
    let in_template = object_standard_template(mdo_type).is_some_and(|template| {
        standard_attributes_for(template, ObjectView::Object).iter().any(|spec| {
            stdx::case::eq_ignore_case(spec.kind.russian_name(), name)
                || stdx::case::eq_ignore_case(spec.kind.english_name(), name)
        })
    });
    if in_template {
        return true;
    }
    let any_eq = |names: &[&str]| names.iter().any(|n| stdx::case::eq_ignore_case(name, n));
    match mdo_type {
        MdoType::ChartOfAccounts => any_eq(&["Вид", "Type", "Забалансовый", "OffBalance"]),
        MdoType::Queue => any_eq(&["Позиция", "Position", "КоличествоПопыток", "AttemptCount"]),
        MdoType::InformationRegister | MdoType::AccumulationRegister => any_eq(&[
            "Активность",
            "Active",
            "НомерСтроки",
            "LineNumber",
            "Регистратор",
            "Recorder",
            "Период",
            "Period",
        ]),
        MdoType::AccountingRegister | MdoType::CalculationRegister => any_eq(&[
            "Активность",
            "Active",
            "НомерСтроки",
            "LineNumber",
            "Регистратор",
            "Recorder",
        ]),
        _ => false,
    }
}

/// Whether `name` is the name (Russian or English) of a standard attribute of a document:
/// the subset of [`is_standard_attribute_name`] the platform gives a document object, so
/// `Код` or `Период` do not pass. Case-insensitive.
pub fn is_document_standard_attribute_name(name: &str) -> bool {
    is_standard_attribute_for(MdoType::Document, name)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AttributeType {
    String {
        length: Option<u32>,
    },
    Number {
        precision: u8,
        scale: u8,
    },
    Boolean,
    Date,
    DateTime,
    Ref {
        mdo_type: MdoType,
        name: String,
    },
    /// `cfg:InformationRegisterRecordManager.<Имя>` — the type of the main attribute
    /// `Запись` of an information register record form. Only information registers
    /// have a record manager, so the register kind is implied.
    InformationRegisterRecordManager {
        name: String,
    },
    AnyRef,
    AnyObjectRef {
        mdo_type: MdoType,
    },
    Uuid,
    ValueStorage,
    DefinedType {
        name: String,
    },
    /// `cfg:Characteristic.<Имя>` — a characteristic value constrained by the chart of
    /// characteristic types `name`. Not a `Ref` to that chart: the actual type of the
    /// value is decided by the data through the chart's `ТипЗначения`, so the field set
    /// behind it is unknown, whereas a genuine chart reference has a complete one.
    CharacteristicValue {
        name: String,
    },
    Composite {
        types: Vec<AttributeType>,
    },
    Platform(PlatformValueType),
    /// A platform type identified by its canonical Russian name, resolved from
    /// the platform catalogue by stripping the XML namespace prefix
    /// (`v8ui:`, `mxl:`, `d5p1:`, …) and looking the local name up there.
    PlatformNamed(String),
    /// A type name preserved from XML when this build cannot resolve it. Keeping the
    /// source token lets metadata consumers report an honest partial type description.
    UnknownNamed(String),
    Unknown,
}

impl AttributeType {
    /// Heap bytes owned by this type: the `name`/`types` payload of the
    /// name-carrying and composite variants; every other variant is a plain enum
    /// discriminant (plus `Copy` payloads) and owns no heap.
    pub fn estimated_heap_size(&self) -> usize {
        match self {
            Self::Ref { name, .. }
            | Self::InformationRegisterRecordManager { name }
            | Self::DefinedType { name }
            | Self::CharacteristicValue { name }
            | Self::PlatformNamed(name) => name.capacity(),
            Self::Composite { types } => {
                stdx::heap::vec_bytes::<AttributeType>(types.len())
                    + types.iter().map(AttributeType::estimated_heap_size).sum::<usize>()
            }
            Self::UnknownNamed(name) => name.capacity(),
            Self::String { .. }
            | Self::Number { .. }
            | Self::Boolean
            | Self::Date
            | Self::DateTime
            | Self::AnyRef
            | Self::AnyObjectRef { .. }
            | Self::Uuid
            | Self::ValueStorage
            | Self::Platform(_)
            | Self::Unknown => 0,
        }
    }

    /// The metadata object a reference-shaped attribute type names, with the
    /// characteristic value folded onto the chart it draws its kinds from.
    ///
    /// Call this where a consumer has not yet decided what a characteristic
    /// value's own composition means: a bare `AttributeType::Ref` match silently
    /// drops the value, because the parser stopped spelling it as a chart
    /// reference.
    pub fn as_reference_target(&self) -> Option<(MdoType, &str)> {
        match self {
            Self::Ref { mdo_type, name } => Some((*mdo_type, name.as_str())),
            Self::CharacteristicValue { name } => {
                Some((MdoType::ChartOfCharacteristicTypes, name.as_str()))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlatformValueType {
    ValueList,
    ValueTable,
    ValueTree,
    StandardPeriod,
    StandardBeginningDate,
    TypeDescription,
    FixedStructure,
    FixedArray,
    FixedMap,
    Type,
    Null,
    FormattedString,
    SpreadsheetDocument,
    FormattedDocument,
    Picture,
    Color,
    Font,
    Chart,
    GanttChart,
    SettingsComposer,
    DataCompositionFilter,
    DynamicList,
    ConstantsSet,
    ReportBuilder,
}

impl PlatformValueType {
    pub fn russian_name(self) -> &'static str {
        match self {
            Self::ValueList => "СписокЗначений",
            Self::ValueTable => "ТаблицаЗначений",
            Self::ValueTree => "ДеревоЗначений",
            Self::StandardPeriod => "СтандартныйПериод",
            Self::StandardBeginningDate => "СтандартнаяДатаНачала",
            Self::TypeDescription => "ОписаниеТипов",
            Self::FixedStructure => "ФиксированнаяСтруктура",
            Self::FixedArray => "ФиксированныйМассив",
            Self::FixedMap => "ФиксированноеСоответствие",
            Self::Type => "Тип",
            Self::Null => "Null",
            Self::FormattedString => "ФорматированнаяСтрока",
            Self::SpreadsheetDocument => "ТабличныйДокумент",
            Self::FormattedDocument => "ФорматированныйДокумент",
            Self::Picture => "Картинка",
            Self::Color => "Цвет",
            Self::Font => "Шрифт",
            Self::Chart => "Диаграмма",
            Self::GanttChart => "ДиаграммаГанта",
            Self::SettingsComposer => "КомпоновщикНастроекКомпоновкиДанных",
            Self::DataCompositionFilter => "ОтборКомпоновкиДанных",
            Self::DynamicList => "ДинамическийСписок",
            Self::ConstantsSet => "КонстантыНабор",
            Self::ReportBuilder => "ПостроительОтчета",
        }
    }

    pub fn english_name(self) -> String {
        match self {
            Self::SettingsComposer => "DataCompositionSettingsComposer".to_string(),
            other => format!("{other:?}"),
        }
    }
}

impl MetadataObject {
    pub fn new(mdo_type: MdoType, name: impl Into<String>) -> Self {
        Self {
            mdo_type,
            name: name.into(),
            name_en: None,
            read_properties: Default::default(),
            attributes: Vec::new(),
            tabular_sections: Vec::new(),
            children: Vec::new(),
            enum_values: Vec::new(),
            predefined_items: Vec::new(),
            predefined_unread: false,
            predefined_read: false,
            check_unique: false,
            code_series: crate::enums::CodeSeries::default(),
            constant_type: None,
            register_records: Vec::new(),
            posting: None,
            register_records_writing: None,
            max_ext_dimension_count: None,
            uuid: None,
            object_belonging: crate::ObjectBelonging::Own,
            extended_configuration_object: None,
            common_attributes: Vec::new(),
            independent_separators: Vec::new(),
            common_attributes_open: false,
            known_absent_standard_attributes: Vec::new(),
            unknown_conditional_standard_attributes: Vec::new(),
            standard_props: StandardAttrProps::default(),
            inherited_type_attributes: Vec::new(),
        }
    }

    pub fn with_details(
        mdo_type: MdoType,
        name: impl Into<String>,
        name_en: Option<String>,
        attributes: Vec<Attribute>,
    ) -> Self {
        Self {
            mdo_type,
            name: name.into(),
            name_en,
            read_properties: Default::default(),
            attributes,
            tabular_sections: Vec::new(),
            children: Vec::new(),
            enum_values: Vec::new(),
            predefined_items: Vec::new(),
            predefined_unread: false,
            predefined_read: false,
            check_unique: false,
            code_series: crate::enums::CodeSeries::default(),
            constant_type: None,
            register_records: Vec::new(),
            posting: None,
            register_records_writing: None,
            max_ext_dimension_count: None,
            uuid: None,
            object_belonging: crate::ObjectBelonging::Own,
            extended_configuration_object: None,
            common_attributes: Vec::new(),
            independent_separators: Vec::new(),
            common_attributes_open: false,
            known_absent_standard_attributes: Vec::new(),
            unknown_conditional_standard_attributes: Vec::new(),
            standard_props: StandardAttrProps::default(),
            inherited_type_attributes: Vec::new(),
        }
    }

    pub fn register_records(&self) -> &[(MdoType, Name)] {
        &self.register_records
    }

    pub fn set_register_records(&mut self, records: Vec<(MdoType, Name)>) {
        self.register_records = records;
    }

    /// Effective register-record writing mode on posting: `None` when the object is not a
    /// document, denies posting, or does not state the mode.
    pub fn effective_register_records_writing(&self) -> Option<crate::RegisterRecordsWriting> {
        if self.mdo_type != MdoType::Document || self.posting == Some(crate::DocumentPosting::Deny)
        {
            return None;
        }
        self.register_records_writing
    }

    pub fn set_max_ext_dimension_count(&mut self, count: Option<u32>) {
        self.max_ext_dimension_count = count;
    }

    /// Apply an extension overlay onto this object, replacing same-named members,
    /// merging same-named tabular sections and recursing into children. Names
    /// match case-insensitively, Cyrillic included. This is the single source of
    /// truth for per-object extension merge semantics, shared by whole-configuration merge
    /// ([`crate::Configuration::merge_extension_overlay`]) and per-object
    /// resolution.
    pub fn apply_extension_overlay(&mut self, overlay: &MetadataObject) {
        self.predefined_unread |= self.read_properties.apply_overlay(&overlay.read_properties);
        if overlay.name_en.is_some() {
            self.name_en = overlay.name_en.clone();
        }
        if overlay.constant_type.is_some() {
            self.constant_type = overlay.constant_type.clone();
        }

        for attr in &overlay.attributes {
            let mut attr = attr.clone();
            if let Some(existing) = self
                .attributes
                .iter()
                .find(|existing| stdx::case::eq_ignore_case(&existing.name, &attr.name))
            {
                attr.name = existing.name.clone();
                if overlay
                    .inherited_type_attributes
                    .iter()
                    .any(|name| stdx::case::eq_ignore_case(name, &attr.name))
                {
                    attr.attr_type = existing.attr_type.clone();
                }
            }
            self.attributes
                .retain(|existing| !stdx::case::eq_ignore_case(&existing.name, &attr.name));
            self.attributes.push(attr);
        }

        for tabular_section in &overlay.tabular_sections {
            if let Some(base_section) = self.tabular_sections.iter_mut().find(|existing| {
                stdx::case::eq_ignore_case(existing.name(), tabular_section.name())
            }) {
                base_section.apply_extension_overlay(tabular_section);
            } else {
                self.tabular_sections.push(tabular_section.clone());
            }
        }

        for child in &overlay.children {
            if let Some(base_child) = self.children.iter_mut().find(|existing| {
                existing.mdo_type == child.mdo_type
                    && stdx::case::eq_ignore_case(&existing.name, &child.name)
            }) {
                base_child.apply_extension_overlay(child);
            } else {
                self.children.push(child.clone());
            }
        }

        for enum_value in &overlay.enum_values {
            self.enum_values
                .retain(|existing| !stdx::case::eq_ignore_case(&existing.name, &enum_value.name));
            self.enum_values.push(enum_value.clone());
        }

        // A base set nobody read is not known to be empty, so items an extension adds
        // on top of it do not make the merged set complete.
        self.predefined_unread |= overlay.predefined_unread
            || (self.predefined_items.is_empty()
                && !self.predefined_read
                && !overlay.predefined_items.is_empty());
        for predefined_item in &overlay.predefined_items {
            self.predefined_items.retain(|existing| {
                !stdx::case::eq_ignore_case(&existing.name, &predefined_item.name)
            });
            self.predefined_items.push(predefined_item.clone());
        }

        // Adopted documents list the movements supplied by the extension.
        for (kind, name) in overlay.register_records() {
            if !self.register_records.iter().any(|(existing_kind, existing_name)| {
                existing_kind == kind && stdx::case::eq_ignore_case(existing_name, name)
            }) {
                self.register_records.push((*kind, name.clone()));
            }
        }
        if overlay.posting.is_some() {
            self.posting = overlay.posting;
        }
        if overlay.register_records_writing.is_some() {
            self.register_records_writing = overlay.register_records_writing;
        }
        if overlay.max_ext_dimension_count.is_some() {
            self.max_ext_dimension_count = overlay.max_ext_dimension_count;
        }
        if let Some(code_series) = overlay.standard_props.code_series {
            self.code_series = code_series;
        }
        if let Some(check_unique) = overlay.standard_props.check_unique {
            self.check_unique = check_unique;
        }

        for name in &overlay.unknown_conditional_standard_attributes {
            self.known_absent_standard_attributes
                .retain(|existing| !stdx::case::eq_ignore_case(existing, name));
            if !self
                .unknown_conditional_standard_attributes
                .iter()
                .any(|existing| stdx::case::eq_ignore_case(existing, name))
            {
                self.unknown_conditional_standard_attributes.push(name.clone());
            }
        }
        for name in &overlay.known_absent_standard_attributes {
            self.unknown_conditional_standard_attributes
                .retain(|existing| !stdx::case::eq_ignore_case(existing, name));
            self.attributes.retain(|attribute| !stdx::case::eq_ignore_case(&attribute.name, name));
            if !self
                .known_absent_standard_attributes
                .iter()
                .any(|existing| stdx::case::eq_ignore_case(existing, name))
            {
                self.known_absent_standard_attributes.push(name.clone());
            }
        }
        for attribute in &overlay.attributes {
            self.known_absent_standard_attributes
                .retain(|name| !stdx::case::eq_ignore_case(name, &attribute.name));
            self.unknown_conditional_standard_attributes
                .retain(|name| !stdx::case::eq_ignore_case(name, &attribute.name));
        }

        // Resetting `DependenceOnCalculationTypes` to `DontUse` removes both
        // `ПериодДействияБазовый` and the three derived dependency tabular sections.
        if self.mdo_type == MdoType::ChartOfCalculationTypes
            && overlay
                .known_absent_standard_attributes
                .iter()
                .any(|name| stdx::case::eq_ignore_case(name, "ПериодДействияБазовый"))
        {
            self.tabular_sections.retain(|ts| {
                !matches!(
                    ts.name_en(),
                    Some(
                        "BaseCalculationTypes"
                            | "LeadingCalculationTypes"
                            | "DisplacingCalculationTypes"
                    )
                ) && !stdx::case::eq_ignore_case(ts.name(), "БазовыеВидыРасчета")
                    && !stdx::case::eq_ignore_case(ts.name(), "ВедущиеВидыРасчета")
                    && !stdx::case::eq_ignore_case(ts.name(), "ВытесняющиеВидыРасчета")
            });
        }

        // Reconcile composite standard attributes (`Код`, `Номер`, `ЭтоГруппа`) from the
        // merged scalar properties so partial extension overrides (e.g. `codeType` without
        // `codeLength`, or `codeLength` without `codeType`) derive the exact combined type.
        self.standard_props.apply_overlay(&overlay.standard_props);
        if matches!(
            self.mdo_type,
            MdoType::Catalog
                | MdoType::ChartOfCalculationTypes
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ExchangePlan
        ) && (overlay.standard_props.code_is_numeric.is_some()
            || overlay.standard_props.code_length.is_some())
        {
            if let Some(len) = self.standard_props.code_length.filter(|&l| l > 0) {
                let code_type =
                    if matches!(self.mdo_type, MdoType::Catalog | MdoType::ChartOfCalculationTypes)
                        && self.standard_props.code_is_numeric == Some(true)
                    {
                        AttributeType::Number { precision: len.min(u8::MAX as u32) as u8, scale: 0 }
                    } else {
                        AttributeType::String { length: Some(len) }
                    };
                if let Some(attr) =
                    self.attributes.iter_mut().find(|a| stdx::case::eq_ignore_case(&a.name, "Код"))
                {
                    attr.attr_type = code_type;
                } else if !self
                    .known_absent_standard_attributes
                    .iter()
                    .any(|n| stdx::case::eq_ignore_case(n, "Код"))
                {
                    self.attributes.push(Attribute {
                        name: "Код".to_string(),
                        name_en: Some("Code".to_string()),
                        attr_type: code_type,
                    });
                }
            }
        }
        if matches!(self.mdo_type, MdoType::Document | MdoType::BusinessProcess | MdoType::Task)
            && (overlay.standard_props.number_is_numeric.is_some()
                || overlay.standard_props.number_length.is_some())
        {
            if let Some(len) = self.standard_props.number_length.filter(|&l| l > 0) {
                let num_type = if self.standard_props.number_is_numeric == Some(true) {
                    AttributeType::Number { precision: len.min(u8::MAX as u32) as u8, scale: 0 }
                } else {
                    AttributeType::String { length: Some(len) }
                };
                if let Some(attr) = self
                    .attributes
                    .iter_mut()
                    .find(|a| stdx::case::eq_ignore_case(&a.name, "Номер"))
                {
                    attr.attr_type = num_type;
                } else if !self
                    .known_absent_standard_attributes
                    .iter()
                    .any(|n| stdx::case::eq_ignore_case(n, "Номер"))
                {
                    self.attributes.push(Attribute {
                        name: "Номер".to_string(),
                        name_en: Some("Number".to_string()),
                        attr_type: num_type,
                    });
                }
            }
        }
        // For Adopted overlays (which inherit omitted properties from base), re-derive
        // `ЭтоГруппа` from the merged `hierarchical` + `hierarchyType` pair (both proven
        // present and proven absent).
        if self.mdo_type == MdoType::Catalog
            && overlay.object_belonging == crate::ObjectBelonging::Adopted
            && (overlay.standard_props.hierarchical.is_some()
                || overlay.standard_props.hierarchy_folders_and_items.is_some())
        {
            if self.standard_props.hierarchical == Some(true)
                && self.standard_props.hierarchy_folders_and_items == Some(true)
            {
                self.known_absent_standard_attributes
                    .retain(|n| !stdx::case::eq_ignore_case(n, "ЭтоГруппа"));
                self.unknown_conditional_standard_attributes
                    .retain(|n| !stdx::case::eq_ignore_case(n, "ЭтоГруппа"));
                if !self.attributes.iter().any(|a| stdx::case::eq_ignore_case(&a.name, "ЭтоГруппа"))
                {
                    self.attributes.push(Attribute {
                        name: "ЭтоГруппа".to_string(),
                        name_en: Some("IsFolder".to_string()),
                        attr_type: AttributeType::Boolean,
                    });
                }
            } else if self.standard_props.hierarchical == Some(false)
                || self.standard_props.hierarchy_folders_and_items == Some(false)
            {
                self.attributes.retain(|a| !stdx::case::eq_ignore_case(&a.name, "ЭтоГруппа"));
                self.unknown_conditional_standard_attributes
                    .retain(|n| !stdx::case::eq_ignore_case(n, "ЭтоГруппа"));
                if !self
                    .known_absent_standard_attributes
                    .iter()
                    .any(|n| stdx::case::eq_ignore_case(n, "ЭтоГруппа"))
                {
                    self.known_absent_standard_attributes.push("ЭтоГруппа".to_string());
                }
            }
        }

        crate::common_attribute::merge_common_attribute_fields(
            &mut self.common_attributes,
            &overlay.common_attributes,
        );
        crate::common_attribute::merge_common_attribute_fields(
            &mut self.independent_separators,
            &overlay.independent_separators,
        );
        self.common_attributes_open |= overlay.common_attributes_open;
    }

    /// Record which common attributes apply to this object.
    pub fn set_common_attributes(
        &mut self,
        applied: crate::common_attribute::ObjectCommonAttributes,
    ) {
        self.common_attributes = applied.fields;
        self.independent_separators = applied.independent_separators;
        self.common_attributes_open = applied.open;
    }

    pub fn uuid(&self) -> Option<&Uuid> {
        self.uuid.as_ref()
    }

    pub fn object_belonging(&self) -> crate::ObjectBelonging {
        self.object_belonging
    }

    pub fn extends_uuid(&self) -> Option<&Uuid> {
        self.extended_configuration_object.as_ref()
    }

    pub fn set_object_belonging(&mut self, value: crate::ObjectBelonging) {
        self.object_belonging = value;
    }

    pub fn set_extends_uuid(&mut self, value: Uuid) {
        self.extended_configuration_object = Some(value);
    }

    pub fn adopts(&self, base: &MetadataObject) -> bool {
        self.object_belonging == crate::ObjectBelonging::Adopted
            && self.mdo_type == base.mdo_type
            && stdx::case::eq_ignore_case(&self.name, &base.name)
            && base.uuid.as_ref().is_some_and(|uuid| Some(uuid) == self.extends_uuid())
    }

    pub fn set_uuid(&mut self, uuid: Uuid) {
        self.uuid = Some(uuid);
    }

    pub fn set_constant_type(&mut self, value: AttributeType) {
        self.constant_type = Some(value);
    }

    pub fn set_check_unique(&mut self, value: bool) {
        self.check_unique = value;
    }

    pub fn set_code_series(&mut self, value: crate::enums::CodeSeries) {
        self.code_series = value;
    }

    pub fn is_find_by_code_safe(&self) -> bool {
        match self.mdo_type {
            MdoType::Catalog | MdoType::ChartOfCharacteristicTypes | MdoType::ChartOfAccounts => {
                self.check_unique && self.code_series.is_whole()
            }
            // A chart of calculation types is flat (no hierarchy/owner) and has no
            // code-series scoping, so enabled uniqueness control already makes codes
            // unique across the whole chart — НайтиПоКоду is then unambiguous.
            MdoType::ChartOfCalculationTypes => self.check_unique,
            _ => true,
        }
    }

    pub fn add_child(&mut self, child: MetadataObject) {
        self.children.push(child);
    }

    pub fn add_attribute(&mut self, attribute: Attribute) {
        self.attributes.push(attribute);
    }

    pub fn add_tabular_section(&mut self, tabular_section: crate::tabular_section::TabularSection) {
        self.tabular_sections.push(tabular_section);
    }

    pub fn find_child(&self, name: &str) -> Option<&MetadataObject> {
        self.children.iter().find(|child| stdx::case::eq_ignore_case(&child.name, name))
    }

    pub fn find_attribute(&self, name: &str) -> Option<&Attribute> {
        self.attributes.iter().find(|attr| stdx::case::eq_ignore_case(&attr.name, name))
    }

    /// Whether this object's kind declares `name` as a conditional standard attribute
    /// and this object's own properties refute its presence (a non-hierarchical
    /// catalog's `ЭтоГруппа`, a zero-length code's `Код`). The object parse synthesizes
    /// a conditional standard attribute exactly when the object's properties satisfy
    /// its presence condition, so a conditionally declared standard name missing from
    /// `attributes` is proven absent from the configuration's own metadata — no
    /// platform member-surface attestation is involved. Names whose condition is
    /// `Always` are not judged here: their absence from `attributes` is not evidence
    /// (the kind may not carry them at all, or a layer's parse may be partial).
    pub fn absent_conditional_standard_attribute(&self, name: &str) -> bool {
        if self.attributes.iter().any(|attribute| {
            stdx::case::eq_ignore_case(&attribute.name, name)
                || attribute
                    .name_en
                    .as_deref()
                    .is_some_and(|english| stdx::case::eq_ignore_case(english, name))
        }) {
            return false;
        }
        let Some(template) = object_standard_template(self.mdo_type) else { return false };
        let specs = standard_attributes_for(template, ObjectView::Object);
        !self.unknown_conditional_standard_attributes.iter().any(|unknown| {
            stdx::case::eq_ignore_case(unknown, name)
                || specs.iter().any(|spec| {
                    stdx::case::eq_ignore_case(spec.kind.russian_name(), unknown)
                        && stdx::case::eq_ignore_case(spec.kind.english_name(), name)
                })
        }) && self.known_absent_standard_attributes.iter().any(|known| {
            stdx::case::eq_ignore_case(known, name)
                || specs.iter().any(|spec| {
                    stdx::case::eq_ignore_case(spec.kind.russian_name(), known)
                        && stdx::case::eq_ignore_case(spec.kind.english_name(), name)
                })
        })
    }

    /// Whether `name` is a conditional standard attribute of this object's kind whose
    /// presence was neither established (`self.attributes`) nor refuted
    /// (`absent_conditional_standard_attribute`) by the object's XML properties — for
    /// example partial XML omitting `<Hierarchical>` or `<CodeLength>`, a hierarchical
    /// catalog omitting `<HierarchyType>`, or a malformed property value.
    pub fn unknown_conditional_standard_attribute(&self, name: &str) -> bool {
        let Some(template) = object_standard_template(self.mdo_type) else { return false };
        let is_conditional =
            standard_attributes_for(template, ObjectView::Object).iter().any(|spec| {
                spec.condition != bsl_platform::PresenceCondition::Always
                    && (stdx::case::eq_ignore_case(spec.kind.russian_name(), name)
                        || stdx::case::eq_ignore_case(spec.kind.english_name(), name))
            });
        if !is_conditional {
            return false;
        }
        if self.attributes.iter().any(|attribute| {
            stdx::case::eq_ignore_case(&attribute.name, name)
                || attribute
                    .name_en
                    .as_deref()
                    .is_some_and(|english| stdx::case::eq_ignore_case(english, name))
        }) {
            return false;
        }
        !self.absent_conditional_standard_attribute(name)
    }

    pub fn find_tabular_section(
        &self,
        name: &str,
    ) -> Option<&crate::tabular_section::TabularSection> {
        self.tabular_sections.iter().find(|ts| {
            stdx::case::eq_ignore_case(ts.name(), name)
                || ts.name_en().is_some_and(|en| stdx::case::eq_ignore_case(en, name))
        })
    }

    pub fn find_enum_value(&self, name: &str) -> Option<&EnumValue> {
        self.enum_values.iter().find(|ev| {
            stdx::case::eq_ignore_case(&ev.name, name)
                || ev.name_en.as_ref().is_some_and(|en| stdx::case::eq_ignore_case(en, name))
        })
    }

    /// Whether `predefined_items` is the object's whole predefined set, so a name it
    /// lacks is not a predefined item: every layer was read, and the base either had its
    /// file read or yielded items. Without the file the set is not known to be empty.
    pub fn predefined_set_known(&self) -> bool {
        !self.predefined_unread && (self.predefined_read || !self.predefined_items.is_empty())
    }

    pub fn find_predefined_item(&self, name: &str) -> Option<&PredefinedItem> {
        self.predefined_items.iter().find(|pi| {
            stdx::case::eq_ignore_case(&pi.name, name)
                || pi.name_en.as_ref().is_some_and(|en| stdx::case::eq_ignore_case(en, name))
        })
    }

    pub fn find_predefined_account_by_code(
        &self,
        code: &str,
    ) -> Option<&crate::source_content::PredefinedAccount> {
        self.read_properties
            .predefined_accounts
            .as_ref()?
            .iter()
            .find(|account| account.code.as_deref() == Some(code))
    }

    /// Heap bytes owned by this object, memoised by `ide-db`'s `parse_mdo_query`
    /// for Salsa's `heap_size` hook: its own name strings plus every owned
    /// collection, recursing into nested attributes, tabular sections, and
    /// children. New heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        let mut bytes = self.name.capacity();
        bytes += self.read_properties.estimated_heap_size();
        bytes += self.name_en.as_ref().map_or(0, String::capacity);
        bytes += stdx::heap::vec_bytes::<Attribute>(self.attributes.len())
            + self.attributes.iter().map(Attribute::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<crate::tabular_section::TabularSection>(
            self.tabular_sections.len(),
        ) + self
            .tabular_sections
            .iter()
            .map(crate::tabular_section::TabularSection::estimated_heap_size)
            .sum::<usize>();
        bytes += stdx::heap::vec_bytes::<MetadataObject>(self.children.len())
            + self.children.iter().map(MetadataObject::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<EnumValue>(self.enum_values.len())
            + self.enum_values.iter().map(EnumValue::estimated_heap_size).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<PredefinedItem>(self.predefined_items.len())
            + self.predefined_items.iter().map(PredefinedItem::estimated_heap_size).sum::<usize>();
        bytes += self.constant_type.as_ref().map_or(0, AttributeType::estimated_heap_size);
        bytes += stdx::heap::vec_bytes::<(MdoType, Name)>(self.register_records.len())
            + self.register_records.iter().map(|(_, name)| name.capacity()).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<String>(self.known_absent_standard_attributes.len())
            + self.known_absent_standard_attributes.iter().map(String::capacity).sum::<usize>();
        bytes +=
            stdx::heap::vec_bytes::<String>(self.unknown_conditional_standard_attributes.len())
                + self
                    .unknown_conditional_standard_attributes
                    .iter()
                    .map(String::capacity)
                    .sum::<usize>();
        bytes += stdx::heap::vec_bytes::<String>(self.inherited_type_attributes.len())
            + self.inherited_type_attributes.iter().map(String::capacity).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<crate::common_attribute::CommonAttributeField>(
            self.common_attributes.len(),
        ) + self
            .common_attributes
            .iter()
            .map(crate::common_attribute::CommonAttributeField::estimated_heap_size)
            .sum::<usize>();
        bytes += stdx::heap::vec_bytes::<crate::common_attribute::CommonAttributeField>(
            self.independent_separators.len(),
        ) + self
            .independent_separators
            .iter()
            .map(crate::common_attribute::CommonAttributeField::estimated_heap_size)
            .sum::<usize>();
        bytes
    }
}

impl AttributeType {
    /// Format this attribute type for display in Russian (`english = false`) or English
    /// (`english = true`), expanding composite types into `" | "`-separated variants.
    pub fn format_for_locale(&self, english: bool) -> String {
        if let Self::Composite { types } = self {
            return if types.is_empty() {
                (if english {
                    "Composite (empty)"
                } else {
                    "Составной тип (пусто)"
                })
                .to_string()
            } else {
                types.iter().map(|t| t.format_for_locale(english)).collect::<Vec<_>>().join(" | ")
            };
        }
        if !english {
            return self.to_string();
        }
        match self {
            Self::String { length: Some(len) } => format!("String({len})"),
            Self::String { length: None } => "String".to_string(),
            Self::Number { precision, scale } => format!("Number({precision}, {scale})"),
            Self::Boolean => "Boolean".to_string(),
            Self::Date => "Date".to_string(),
            Self::DateTime => "DateTime".to_string(),
            Self::Ref { mdo_type, name } => format!("{}.{name}", mdo_type.english_name()),
            Self::InformationRegisterRecordManager { name } => {
                format!("InformationRegisterRecordManager.{name}")
            }
            Self::AnyRef => "AnyRef".to_string(),
            Self::AnyObjectRef { mdo_type } => mdo_type.english_name().to_string(),
            Self::Uuid => "UUID".to_string(),
            Self::ValueStorage => "ValueStorage".to_string(),
            Self::DefinedType { name } => format!("DefinedType.{name}"),
            Self::CharacteristicValue { name } => format!("ChartOfCharacteristicTypes.{name}"),
            Self::Platform(pvt) => pvt.english_name(),
            Self::PlatformNamed(name) | Self::UnknownNamed(name) => name.clone(),
            Self::Unknown => "Unknown".to_string(),
            Self::Composite { .. } => unreachable!(),
        }
    }
}

impl std::fmt::Display for AttributeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String { length } => {
                write!(f, "Строка")?;
                if let Some(len) = length {
                    write!(f, "({})", len)?;
                }
                Ok(())
            }
            Self::Number { precision, scale } => {
                write!(f, "Число({}, {})", precision, scale)
            }
            Self::Boolean => write!(f, "Булево"),
            Self::Date => write!(f, "Дата"),
            Self::DateTime => write!(f, "ДатаВремя"),
            Self::Ref { mdo_type, name } => {
                write!(f, "{}.{}", mdo_type.russian_name(), name)
            }
            Self::InformationRegisterRecordManager { name } => {
                write!(f, "РегистрСведенийМенеджерЗаписи.{}", name)
            }
            Self::AnyRef => write!(f, "ЛюбаяСсылка"),
            Self::AnyObjectRef { mdo_type } => {
                write!(f, "{}", mdo_type.russian_name())
            }
            Self::Uuid => write!(f, "УникальныйИдентификатор"),
            Self::ValueStorage => write!(f, "ХранилищеЗначения"),
            Self::DefinedType { name } => {
                write!(f, "ОпределяемыйТип.{}", name)
            }
            Self::CharacteristicValue { name } => {
                write!(f, "ПланВидовХарактеристик.{}", name)
            }
            Self::Composite { types } => {
                if types.is_empty() {
                    write!(f, "Составной тип (пусто)")
                } else if types.len() == 1 {
                    write!(f, "{}", types[0])
                } else {
                    write!(f, "Составной тип:")
                }
            }
            Self::Platform(pvt) => write!(f, "{}", pvt.russian_name()),
            Self::PlatformNamed(name) => write!(f, "{}", name),
            Self::UnknownNamed(name) => write!(f, "{}", name),
            Self::Unknown => write!(f, "Неизвестно"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_conditional_standard_attribute_requires_explicit_property_evidence() {
        let synthetic = MetadataObject::new(MdoType::Catalog, "Synthetic");
        assert!(!synthetic.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!synthetic.absent_conditional_standard_attribute("Code"));

        for properties in [
            "<Name>Partial</Name>",
            "<Name>Malformed</Name><Hierarchical>perhaps</Hierarchical><CodeLength>zero</CodeLength>",
            "<Name>MalformedOwners</Name><Owners><Item/></Owners>",
        ] {
            let xml = format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000001"><Properties>{properties}</Properties></Catalog></MetaDataObject>"#
            );
            let parsed = crate::xml_parser::parse_catalog_xml(&xml).unwrap();
            for name in ["ЭтоГруппа", "Родитель", "Код", "Code", "Владелец"] {
                assert!(
                    !parsed.absent_conditional_standard_attribute(name),
                    "{name} must remain unknown for {properties}"
                );
            }
        }
    }

    #[test]
    fn absent_conditional_standard_attribute_reads_the_object_own_properties() {
        let flat = crate::xml_parser::parse_catalog_xml(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="aaaaaaaa-0000-0000-0000-000000000001">
        <Properties>
            <Name>Плоский</Name>
            <Hierarchical>false</Hierarchical>
            <CodeLength>0</CodeLength>
            <DescriptionLength>100</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#,
        )
        .unwrap();

        // Refuted by this object's properties: hierarchy off, zero-length code.
        assert!(flat.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(flat.absent_conditional_standard_attribute("Родитель"));
        assert!(flat.absent_conditional_standard_attribute("Код"));
        assert!(flat.absent_conditional_standard_attribute("код"));
        // Present by the same properties — never judged absent.
        assert!(!flat.absent_conditional_standard_attribute("Наименование"));
        assert!(!flat.absent_conditional_standard_attribute("Ссылка"));
        // Not a standard attribute of the kind at all — the miss stays a gap.
        assert!(!flat.absent_conditional_standard_attribute("СовершеноНеизвестноеИмя"));

        let hierarchical = crate::xml_parser::parse_catalog_xml(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="aaaaaaaa-0000-0000-0000-000000000002">
        <Properties>
            <Name>Иерархический</Name>
            <Hierarchical>true</Hierarchical>
            <CodeLength>9</CodeLength>
            <DescriptionLength>25</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#,
        )
        .unwrap();

        assert!(!hierarchical.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!hierarchical.absent_conditional_standard_attribute("Код"));
        assert!(hierarchical.unknown_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!hierarchical.unknown_conditional_standard_attribute("Код"));
        assert!(!hierarchical.unknown_conditional_standard_attribute("Родитель"));
        assert!(!hierarchical.unknown_conditional_standard_attribute("СовершеноНеизвестноеИмя"));

        let items_only = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
            <Catalog uuid="00000000-0000-0000-0000-000000000006">
                <Properties>
                    <Name>Элементы</Name>
                    <Hierarchical>true</Hierarchical>
                    <HierarchyType>HierarchyOfItems</HierarchyType>
                </Properties>
            </Catalog>
        </MetaDataObject>"#,
        )
        .unwrap();
        assert!(items_only.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!items_only.unknown_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!items_only.unknown_conditional_standard_attribute("Родитель"));

        // Serde data produced before explicit-absence evidence was introduced must
        // deserialize with no proof rather than treating missing facts as false.
        let mut old = serde_json::to_value(MetadataObject::new(MdoType::Catalog, "Old")).unwrap();
        old.as_object_mut().unwrap().remove("known_absent_standard_attributes");
        old.as_object_mut().unwrap().remove("unknown_conditional_standard_attributes");
        let old: MetadataObject = serde_json::from_value(old).unwrap();
        assert!(!old.absent_conditional_standard_attribute("ЭтоГруппа"));
    }

    #[test]
    fn conditional_absence_evidence_merges_as_an_extension_overlay() {
        let base = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000001"><Properties><Name>Тест</Name><Hierarchical>true</Hierarchical><CodeLength>9</CodeLength></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        let overlay = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000002"><Properties><Name>Тест</Name><Hierarchical>false</Hierarchical><CodeLength>0</CodeLength></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        let mut merged = base;
        merged.apply_extension_overlay(&overlay);
        for name in ["ЭтоГруппа", "Родитель", "Код", "Code"] {
            assert!(merged.absent_conditional_standard_attribute(name), "{name}");
        }

        let partial = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000003"><Properties><Name>Тест</Name></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        merged.apply_extension_overlay(&partial);
        assert!(merged.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(merged.absent_conditional_standard_attribute("Code"));

        // An overlay that enables hierarchy without naming HierarchyType leaves
        // IsFolder unknown and must clear the base's absence proof for it.
        let mut hierarchical_only = merged.clone();
        let enable_hierarchy = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000004"><Properties><Name>Тест</Name><Hierarchical>true</Hierarchical></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        hierarchical_only.apply_extension_overlay(&enable_hierarchy);
        assert!(!hierarchical_only.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(hierarchical_only.unknown_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!hierarchical_only.absent_conditional_standard_attribute("Родитель"));
        assert!(!hierarchical_only.unknown_conditional_standard_attribute("Родитель"));
        assert!(hierarchical_only.absent_conditional_standard_attribute("Code"));

        // Likewise, an overlay that supplies HierarchyType=HierarchyFoldersAndItems
        // without repeating <Hierarchical> clears a base HierarchyOfItems refutation.
        let mut items_base = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000005"><Properties><Name>Тест</Name><Hierarchical>true</Hierarchical><HierarchyType>HierarchyOfItems</HierarchyType></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        assert!(items_base.absent_conditional_standard_attribute("ЭтоГруппа"));
        let folders_type_only = crate::xml_parser::parse_catalog_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000006"><Properties><Name>Тест</Name><HierarchyType>HierarchyFoldersAndItems</HierarchyType></Properties></Catalog></MetaDataObject>"#,
        ).unwrap();
        items_base.apply_extension_overlay(&folders_type_only);
        assert!(!items_base.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(items_base.unknown_conditional_standard_attribute("ЭтоГруппа"));
    }

    #[test]
    fn malformed_extension_properties_clear_only_their_own_absence_proofs() {
        let parse = |properties: &str| {
            let xml = format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="aaaaaaaa-0000-0000-0000-000000000001"><Properties><Name>Тест</Name>{properties}</Properties></Catalog></MetaDataObject>"#
            );
            crate::xml_parser::parse_catalog_xml(&xml).unwrap()
        };
        let base = parse(
            "<Hierarchical>false</Hierarchical><CodeLength>0</CodeLength><Owners/><DescriptionLength>0</DescriptionLength>",
        );
        assert!(base.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(base.absent_conditional_standard_attribute("Код"));
        assert!(base.absent_conditional_standard_attribute("Владелец"));
        assert!(base.absent_conditional_standard_attribute("Наименование"));

        let malformed = parse(
            "<Hierarchical>perhaps</Hierarchical><CodeLength>bad</CodeLength><Owners><Item/></Owners>",
        );
        let mut merged = base;
        merged.apply_extension_overlay(&malformed);
        for name in ["ЭтоГруппа", "Родитель", "Код", "Владелец"] {
            assert!(
                !merged.absent_conditional_standard_attribute(name),
                "malformed explicit override must clear only its prior proof: {name}"
            );
        }
        assert!(
            merged.absent_conditional_standard_attribute("Наименование"),
            "the unrelated omitted DescriptionLength inherits the base proof"
        );

        let malformed_owner_ref = parse("<Owners><Item>UnknownOwnerType.Owner</Item></Owners>");
        let mut merged = parse("<Owners/>");
        merged.apply_extension_overlay(&malformed_owner_ref);
        assert!(!merged.absent_conditional_standard_attribute("Владелец"));
        assert!(merged.find_attribute("Владелец").is_some());
    }

    #[test]
    fn russian_plural_covers_exactly_the_manager_backed_kinds() {
        for &mdo in MdoType::all() {
            assert_eq!(
                mdo.russian_plural().is_some(),
                mdo.manager_type_prefix().is_some(),
                "{mdo:?}: a collection name exists iff a manager module does"
            );
        }
    }

    #[test]
    fn russian_plural_round_trips_through_from_plural() {
        for &mdo in MdoType::all() {
            let Some(plural) = mdo.russian_plural() else {
                continue;
            };
            assert_eq!(
                MdoType::from_plural(plural),
                Some(mdo),
                "{mdo:?}: '{plural}' must resolve back to the same kind"
            );
        }
    }

    #[test]
    fn russian_plural_is_spelled_in_russian() {
        // The round-trip alone does not pin the language: `from_plural` accepts the
        // English spellings too, so "Constants" would satisfy it while breaking the
        // canonicalisation every diagnostic message relies on.
        let expected = [
            (MdoType::Catalog, "Справочники"),
            (MdoType::Document, "Документы"),
            (MdoType::InformationRegister, "РегистрыСведений"),
            (MdoType::AccumulationRegister, "РегистрыНакопления"),
            (MdoType::AccountingRegister, "РегистрыБухгалтерии"),
            (MdoType::CalculationRegister, "РегистрыРасчета"),
            (MdoType::ChartOfCharacteristicTypes, "ПланыВидовХарактеристик"),
            (MdoType::ChartOfAccounts, "ПланыСчетов"),
            (MdoType::ChartOfCalculationTypes, "ПланыВидовРасчета"),
            (MdoType::BusinessProcess, "БизнесПроцессы"),
            (MdoType::Task, "Задачи"),
            (MdoType::Enum, "Перечисления"),
            (MdoType::ExchangePlan, "ПланыОбмена"),
            (MdoType::ExternalDataSource, "ВнешниеИсточникиДанных"),
            (MdoType::Constant, "Константы"),
            (MdoType::DataProcessor, "Обработки"),
            (MdoType::Report, "Отчеты"),
            (MdoType::Queue, "Очереди"),
        ];
        for (mdo, plural) in expected {
            assert_eq!(mdo.russian_plural(), Some(plural), "{mdo:?}");
        }
        assert_eq!(
            expected.len(),
            MdoType::all().iter().filter(|mdo| mdo.manager_type_prefix().is_some()).count(),
            "every manager-backed kind must be pinned by name here"
        );
    }

    #[test]
    fn is_standard_attribute_name_matches_every_kind() {
        // Both name forms of every kind must be recognised, and a clearly
        // non-standard name must not be.
        for kind in StandardAttributeKind::ALL {
            assert!(
                is_standard_attribute_name(kind.russian_name()),
                "{} (ru) must be standard",
                kind.russian_name()
            );
            assert!(
                is_standard_attribute_name(kind.english_name()),
                "{} (en) must be standard",
                kind.english_name()
            );
        }
        assert!(is_standard_attribute_name("ссылка"), "case-insensitive");
        assert!(is_standard_attribute_name("ВедущаяЗадача"));
        assert!(!is_standard_attribute_name("ГлавнаяЗадача"));
        assert!(!is_standard_attribute_name("ИНН"));
    }

    #[test]
    fn test_mdo_type_from_str_russian() {
        assert_eq!("Справочник".parse::<MdoType>().ok(), Some(MdoType::Catalog));
        assert_eq!("РегистрСведений".parse::<MdoType>().ok(), Some(MdoType::InformationRegister));
        assert_eq!("Документ".parse::<MdoType>().ok(), Some(MdoType::Document));
    }

    #[test]
    fn test_mdo_type_from_str_english() {
        assert_eq!("Catalog".parse::<MdoType>().ok(), Some(MdoType::Catalog));
        assert_eq!(
            "InformationRegister".parse::<MdoType>().ok(),
            Some(MdoType::InformationRegister)
        );
        assert_eq!("Document".parse::<MdoType>().ok(), Some(MdoType::Document));
    }

    #[test]
    fn test_mdo_type_case_insensitive() {
        assert_eq!("справочник".parse::<MdoType>().ok(), Some(MdoType::Catalog));
        assert_eq!("CATALOG".parse::<MdoType>().ok(), Some(MdoType::Catalog));
        assert_eq!("CaTaLoG".parse::<MdoType>().ok(), Some(MdoType::Catalog));
    }

    #[test]
    fn test_mdo_type_names() {
        assert_eq!(MdoType::Catalog.russian_name(), "Справочник");
        assert_eq!(MdoType::Catalog.english_name(), "Catalog");
    }

    #[test]
    fn test_event_subscription_parses_and_names_but_is_typeless() {
        assert_eq!("ПодпискаНаСобытие".parse::<MdoType>().ok(), Some(MdoType::EventSubscription));
        assert_eq!("EventSubscription".parse::<MdoType>().ok(), Some(MdoType::EventSubscription));
        assert_eq!(MdoType::EventSubscription.russian_name(), "ПодпискаНаСобытие");
        assert_eq!(MdoType::EventSubscription.english_name(), "EventSubscription");
        // Not a data-bearing object: no manager and no ref/object MetadataKind.
        assert_eq!(MdoType::EventSubscription.manager_type_prefix(), None);
        // Excluded from the enumerated set so it never surfaces in MDO completion.
        assert!(!MdoType::all().contains(&MdoType::EventSubscription));
    }

    #[test]
    fn test_scheduled_job_parses_and_names_but_is_typeless() {
        assert_eq!("РегламентноеЗадание".parse::<MdoType>().ok(), Some(MdoType::ScheduledJob));
        assert_eq!("ScheduledJob".parse::<MdoType>().ok(), Some(MdoType::ScheduledJob));
        assert_eq!(MdoType::ScheduledJob.russian_name(), "РегламентноеЗадание");
        assert_eq!(MdoType::ScheduledJob.english_name(), "ScheduledJob");
        assert_eq!(MdoType::ScheduledJob.manager_type_prefix(), None);
        assert!(!MdoType::all().contains(&MdoType::ScheduledJob));
    }

    #[test]
    fn is_standard_attribute_for_respects_mdo_kind_and_register_fields() {
        assert!(!is_standard_attribute_for(MdoType::Document, "Код"));
        assert!(is_standard_attribute_for(MdoType::Catalog, "Код"));
        assert!(is_standard_attribute_for(MdoType::Document, "Номер"));
        assert!(is_standard_attribute_for(MdoType::AccumulationRegister, "Период"));
        assert!(is_standard_attribute_for(MdoType::AccumulationRegister, "Регистратор"));
        assert!(is_standard_attribute_for(MdoType::AccountingRegister, "Активность"));
        assert!(!is_standard_attribute_for(MdoType::AccountingRegister, "Период"));
        assert!(!is_standard_attribute_for(MdoType::AccumulationRegister, "Количество"));
    }

    /// The names an exchange plan does not reserve are free for the configuration, so an
    /// attribute called one of them is the user's own and reaches the graph and the queries.
    #[test]
    fn an_exchange_plan_reserves_its_message_fields_and_no_catalog_names() {
        for name in ["НомерОтправленного", "SentNo", "НомерПринятого", "ReceivedNo", "ДатаОбмена"]
        {
            assert!(is_standard_attribute_for(MdoType::ExchangePlan, name), "{name}");
            assert!(!is_standard_attribute_for(MdoType::Catalog, name), "{name}");
        }
        for name in ["Владелец", "Родитель", "ЭтоГруппа", "Предопределенный"]
        {
            assert!(!is_standard_attribute_for(MdoType::ExchangePlan, name), "{name}");
            assert!(is_standard_attribute_for(MdoType::Catalog, name), "{name}");
        }
    }

    #[test]
    fn test_mdo_type_from_plural() {
        assert_eq!(MdoType::from_plural("Документы"), Some(MdoType::Document));
        assert_eq!(MdoType::from_plural("Справочники"), Some(MdoType::Catalog));
        assert_eq!(MdoType::from_plural("РегистрыСведений"), Some(MdoType::InformationRegister));
        assert_eq!(MdoType::from_plural("РегистрыНакопления"), Some(MdoType::AccumulationRegister));
        assert_eq!(MdoType::from_plural("ПланыСчетов"), Some(MdoType::ChartOfAccounts));

        assert_eq!(MdoType::from_plural("documents"), Some(MdoType::Document));
        assert_eq!(MdoType::from_plural("catalogs"), Some(MdoType::Catalog));
        assert_eq!(
            MdoType::from_plural("InformationRegisters"),
            Some(MdoType::InformationRegister)
        );

        assert_eq!(MdoType::from_plural("ДОКУМЕНТЫ"), Some(MdoType::Document));
        assert_eq!(MdoType::from_plural("CaTaLoGs"), Some(MdoType::Catalog));

        assert_eq!(MdoType::from_plural("InvalidType"), None);
        assert_eq!(MdoType::from_plural(""), None);
    }

    #[test]
    fn extension_overlay_takes_max_ext_dimension_count_when_specified() {
        let mut base = MetadataObject::new(MdoType::ChartOfAccounts, "План1");
        base.set_max_ext_dimension_count(Some(3));
        let mut overlay = MetadataObject::new(MdoType::ChartOfAccounts, "План1");
        overlay.set_max_ext_dimension_count(Some(5));
        base.apply_extension_overlay(&overlay);
        assert_eq!(base.max_ext_dimension_count, Some(5));

        let silent = MetadataObject::new(MdoType::ChartOfAccounts, "План1");
        base.apply_extension_overlay(&silent);
        assert_eq!(base.max_ext_dimension_count, Some(5), "an omitted count stays with the base",);
    }

    #[test]
    fn test_metadata_object_with_attributes() {
        let mut obj = MetadataObject::new(MdoType::Catalog, "Валюты");

        assert_eq!(obj.name, "Валюты");
        assert_eq!(obj.name_en, None);
        assert!(obj.attributes.is_empty());

        obj.add_attribute(Attribute {
            name: "Код".to_string(),
            name_en: Some("Code".to_string()),
            attr_type: AttributeType::String { length: Some(10) },
        });

        obj.add_attribute(Attribute {
            name: "Курс".to_string(),
            name_en: Some("Rate".to_string()),
            attr_type: AttributeType::Number { precision: 15, scale: 4 },
        });

        assert_eq!(obj.attributes.len(), 2);

        let code_attr = obj.find_attribute("Код").unwrap();
        assert_eq!(code_attr.name, "Код");
        assert_eq!(code_attr.name_en, Some("Code".to_string()));
        assert_eq!(code_attr.attr_type, AttributeType::String { length: Some(10) });

        let rate_attr = obj.find_attribute("курс").unwrap();
        assert_eq!(rate_attr.name, "Курс");

        assert!(obj.find_attribute("НесуществующееПоле").is_none());
    }

    #[test]
    fn test_metadata_object_with_details() {
        let attributes = vec![
            Attribute {
                name: "Активен".to_string(),
                name_en: Some("Active".to_string()),
                attr_type: AttributeType::Boolean,
            },
            Attribute {
                name: "Дата".to_string(),
                name_en: Some("Date".to_string()),
                attr_type: AttributeType::Date,
            },
        ];

        let obj = MetadataObject::with_details(
            MdoType::Document,
            "ПриходнаяНакладная",
            Some("GoodsReceipt".to_string()),
            attributes,
        );

        assert_eq!(obj.name, "ПриходнаяНакладная");
        assert_eq!(obj.name_en, Some("GoodsReceipt".to_string()));
        assert_eq!(obj.attributes.len(), 2);
    }

    #[test]
    fn a_characteristic_value_names_the_same_target_as_a_chart_reference() {
        let chart = MdoType::ChartOfCharacteristicTypes;
        let reference = AttributeType::Ref { mdo_type: chart, name: "Виды".to_string() };
        let value = AttributeType::CharacteristicValue { name: "Виды".to_string() };
        assert_eq!(reference.as_reference_target(), Some((chart, "Виды")));
        assert_eq!(value.as_reference_target(), Some((chart, "Виды")));
        // The control: a scalar names no metadata object.
        assert_eq!(AttributeType::Boolean.as_reference_target(), None);
    }

    #[test]
    fn test_attribute_types() {
        let attr_string = AttributeType::String { length: Some(100) };
        assert_eq!(attr_string, AttributeType::String { length: Some(100) });

        let attr_number = AttributeType::Number { precision: 10, scale: 2 };
        assert_eq!(attr_number, AttributeType::Number { precision: 10, scale: 2 });

        let attr_ref =
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".to_string() };
        assert_eq!(
            attr_ref,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".to_string() }
        );

        let attr_boolean = AttributeType::Boolean;
        assert_eq!(attr_boolean, AttributeType::Boolean);

        let attr_date = AttributeType::Date;
        assert_eq!(attr_date, AttributeType::Date);

        let attr_datetime = AttributeType::DateTime;
        assert_eq!(attr_datetime, AttributeType::DateTime);

        let attr_unknown = AttributeType::Unknown;
        assert_eq!(attr_unknown, AttributeType::Unknown);
    }

    #[test]
    fn test_composite_type_display() {
        let single = AttributeType::Composite {
            types: vec![AttributeType::Ref {
                mdo_type: MdoType::Enum,
                name: "ВидДействия".to_string(),
            }],
        };
        assert_eq!(single.to_string(), "Перечисление.ВидДействия");

        let composite = AttributeType::Composite {
            types: vec![
                AttributeType::Ref {
                    mdo_type: MdoType::Enum,
                    name: "ВидыУсловийОтбораИсходящихПисем".to_string(),
                },
                AttributeType::Ref {
                    mdo_type: MdoType::Enum,
                    name: "ВидыДействийПриОбработкеИсходящихПисем".to_string(),
                },
                AttributeType::Ref {
                    mdo_type: MdoType::Enum,
                    name: "ВидыУсловийОтбораВходящихПисем".to_string(),
                },
                AttributeType::Ref {
                    mdo_type: MdoType::Enum,
                    name: "ВидыДействийПриОбработкеВходящихПисем".to_string(),
                },
            ],
        };

        let display = composite.to_string();
        assert_eq!(display, "Составной тип:");
    }

    #[test]
    fn test_any_object_ref_display() {
        let catalog_ref = AttributeType::AnyObjectRef { mdo_type: MdoType::Catalog };
        assert_eq!(catalog_ref.to_string(), "Справочник");

        let document_ref = AttributeType::AnyObjectRef { mdo_type: MdoType::Document };
        assert_eq!(document_ref.to_string(), "Документ");

        let bp_ref = AttributeType::AnyObjectRef { mdo_type: MdoType::BusinessProcess };
        assert_eq!(bp_ref.to_string(), "БизнесПроцесс");

        let enum_ref = AttributeType::AnyObjectRef { mdo_type: MdoType::Enum };
        assert_eq!(enum_ref.to_string(), "Перечисление");
    }

    #[test]
    fn metadata_object_heap_counts_attributes_and_children() {
        let mut obj = MetadataObject::new(MdoType::Catalog, "Номенклатура");
        let attr = Attribute {
            name: "Артикул".to_string(),
            name_en: Some("Code".to_string()),
            attr_type: AttributeType::String { length: Some(25) },
        };
        let owned_strings =
            attr.name.capacity() + attr.name_en.as_ref().unwrap().capacity() + obj.name.capacity();
        obj.add_attribute(attr);
        obj.add_child(MetadataObject::new(MdoType::Catalog, "ВложеннаяГруппа"));

        let bytes = obj.estimated_heap_size();
        // At least the owned name/attribute strings plus the child's own name;
        // well under a kilobyte for two small entries.
        assert!(bytes > owned_strings);
        assert!(bytes < 1024);
    }

    #[test]
    fn test_is_plural_form() {
        assert!(MdoType::is_plural_form("Документы"));
        assert!(MdoType::is_plural_form("Справочники"));
        assert!(MdoType::is_plural_form("РегистрыСведений"));

        assert!(MdoType::is_plural_form("Documents"));
        assert!(MdoType::is_plural_form("Catalogs"));
        assert!(MdoType::is_plural_form("InformationRegisters"));

        assert!(MdoType::is_plural_form("ДОКУМЕНТЫ"));
        assert!(MdoType::is_plural_form("документы"));
        assert!(MdoType::is_plural_form("ДоКуМеНтЫ"));
        assert!(MdoType::is_plural_form("CATALOGS"));
        assert!(MdoType::is_plural_form("catalogs"));

        assert!(!MdoType::is_plural_form("Документ"));
        assert!(!MdoType::is_plural_form("Document"));
        assert!(!MdoType::is_plural_form("Справочник"));

        assert!(!MdoType::is_plural_form(""));
        assert!(!MdoType::is_plural_form("InvalidType"));
    }
}
