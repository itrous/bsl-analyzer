use std::sync::Arc;

use bsl_metadata::{MdoType, Name};

use crate::facet::{
    ArrayFacet, CommonModuleFacet, DateFacet, FormBindingFacet, FormDataFacet, FormElementFacet,
    FunctionFacet, ManagerFacet, MapFacet, MdoRefFacet, MetaObjFacet, MetaRefFacet, NumberFacet,
    PlatformObjectFacet, ProjectionFacet, StringFacet, StructureFacet, TableFacet,
};

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct TypeId(pub(crate) u64);

impl TypeId {
    pub fn raw(self) -> u64 {
        self.0
    }

    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

pub use bsl_config::ConfigId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MetadataKind {
    CatalogRef,
    DocumentRef,
    DocumentObject,
    CatalogObject,
    InformationRegisterRecordManager,
    InformationRegisterRecordSet,
    AccumulationRegisterRecordSet,
    AccountingRegisterRecordSet,
    CalculationRegisterRecordSet,
    InformationRegisterRecord,
    AccumulationRegisterRecord,
    AccountingRegisterRecord,
    CalculationRegisterRecord,
    EnumRef,
    TaskRef,
    TaskObject,
    BusinessProcessRef,
    BusinessProcessObject,
    DataProcessorObject,
    ReportObject,
    /// `ВнешняяОбработкаОбъект.<Имя>`: the object of an EPF export. Its members
    /// come from the export's own metadata; its platform methods and properties
    /// from the bare platform type `ВнешняяОбработка`, not from a manager prefix.
    ExternalDataProcessorObject,
    /// `ВнешнийОтчетОбъект.<Имя>`: the ERF counterpart.
    ExternalReportObject,
    /// `КонстантаМенеджерЗначения.<Имя>`: what `Константы.<Имя>.СоздатьМенеджерЗначения()`
    /// returns. Its user methods are the exports of the constant's `ValueManagerModule`,
    /// which the module index files in the constant's object slot.
    ConstantValueManager,
    /// `ОчередьСообщение.<Имя>` (`QueueMessage.<Name>`): message record of a 1C 8.5 Queue.
    QueueMessage,
    ExchangePlanRef,
    ExchangePlanObject,
    ChartOfAccountsRef,
    ChartOfAccountsObject,
    ChartOfCharacteristicTypesRef,
    ChartOfCharacteristicTypesObject,
    ChartOfCalculationTypesRef,
    ChartOfCalculationTypesObject,
    InformationRegisterRef,
    AccumulationRegisterRef,
    AccountingRegisterRef,
    CalculationRegisterRef,
    RegisterDimension {
        parent: MdoType,
    },
    RegisterResource {
        parent: MdoType,
    },
    RegisterAttribute {
        parent: MdoType,
    },
    RegisterFilter {
        parent: MdoType,
    },
    TabularSection {
        parent: MdoType,
    },
    TabularSectionRow {
        parent: MdoType,
    },
    /// `СправочникВыборка.<Имя>` (`CatalogSelection.<Name>`): the cursor `Выбрать()` of an
    /// object manager returns. It reads the members of the reference it stands on, and none
    /// of them can be written.
    Selection {
        parent: MdoType,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MetadataReferenceKind {
    Role,
    EventSubscription,
    ScheduledJob,
    HttpService,
    WebService,
    Subsystem,
}

impl MetadataReferenceKind {
    pub const ALL: &'static [Self] = &[
        Self::Role,
        Self::EventSubscription,
        Self::ScheduledJob,
        Self::HttpService,
        Self::WebService,
        Self::Subsystem,
    ];

    pub fn from_plural(s: &str) -> Option<Self> {
        let lower = stdx::case::fold_lower_per_char(s).replace('ё', "е");
        match lower.as_str() {
            "роли" | "roles" => Some(Self::Role),
            "подпискинасобытия" | "eventsubscriptions" => {
                Some(Self::EventSubscription)
            }
            "регламентныезадания" | "scheduledjobs" => Some(Self::ScheduledJob),
            "httpсервисы" | "httpservices" => Some(Self::HttpService),
            "webсервисы" | "webservices" => Some(Self::WebService),
            "подсистемы" | "subsystems" => Some(Self::Subsystem),
            _ => None,
        }
    }

    pub const fn russian_singular(self) -> &'static str {
        match self {
            Self::Role => "Роль",
            Self::EventSubscription => "ПодпискаНаСобытие",
            Self::ScheduledJob => "РегламентноеЗадание",
            Self::HttpService => "HTTPСервис",
            Self::WebService => "WebСервис",
            Self::Subsystem => "Подсистема",
        }
    }

    pub const fn english_singular(self) -> &'static str {
        match self {
            Self::Role => "Role",
            Self::EventSubscription => "EventSubscription",
            Self::ScheduledJob => "ScheduledJob",
            Self::HttpService => "HTTPService",
            Self::WebService => "WebService",
            Self::Subsystem => "Subsystem",
        }
    }

    pub const fn russian_plural(self) -> &'static str {
        match self {
            Self::Role => "Роли",
            Self::EventSubscription => "ПодпискиНаСобытия",
            Self::ScheduledJob => "РегламентныеЗадания",
            Self::HttpService => "HTTPСервисы",
            Self::WebService => "WebСервисы",
            Self::Subsystem => "Подсистемы",
        }
    }

    pub const fn english_plural(self) -> &'static str {
        match self {
            Self::Role => "Roles",
            Self::EventSubscription => "EventSubscriptions",
            Self::ScheduledJob => "ScheduledJobs",
            Self::HttpService => "HTTPServices",
            Self::WebService => "WebServices",
            Self::Subsystem => "Subsystems",
        }
    }
}

impl MetadataKind {
    pub fn object_kind_for(mdo_type: MdoType) -> Option<Self> {
        match mdo_type {
            MdoType::Catalog => Some(MetadataKind::CatalogObject),
            MdoType::Document => Some(MetadataKind::DocumentObject),
            MdoType::ExchangePlan => Some(MetadataKind::ExchangePlanObject),
            MdoType::ChartOfAccounts => Some(MetadataKind::ChartOfAccountsObject),
            MdoType::Task => Some(MetadataKind::TaskObject),
            MdoType::BusinessProcess => Some(MetadataKind::BusinessProcessObject),
            MdoType::DataProcessor => Some(MetadataKind::DataProcessorObject),
            MdoType::Report => Some(MetadataKind::ReportObject),
            MdoType::ExternalDataProcessor => Some(MetadataKind::ExternalDataProcessorObject),
            MdoType::ExternalReport => Some(MetadataKind::ExternalReportObject),
            MdoType::ChartOfCharacteristicTypes => {
                Some(MetadataKind::ChartOfCharacteristicTypesObject)
            }
            MdoType::ChartOfCalculationTypes => Some(MetadataKind::ChartOfCalculationTypesObject),
            _ => None,
        }
    }

    pub fn ref_kind_for(mdo_type: MdoType) -> Option<Self> {
        match mdo_type {
            MdoType::Catalog => Some(MetadataKind::CatalogRef),
            MdoType::Document => Some(MetadataKind::DocumentRef),
            MdoType::Enum => Some(MetadataKind::EnumRef),
            MdoType::Task => Some(MetadataKind::TaskRef),
            MdoType::BusinessProcess => Some(MetadataKind::BusinessProcessRef),
            MdoType::ExchangePlan => Some(MetadataKind::ExchangePlanRef),
            MdoType::ChartOfAccounts => Some(MetadataKind::ChartOfAccountsRef),
            MdoType::ChartOfCharacteristicTypes => {
                Some(MetadataKind::ChartOfCharacteristicTypesRef)
            }
            MdoType::ChartOfCalculationTypes => Some(MetadataKind::ChartOfCalculationTypesRef),
            MdoType::InformationRegister => Some(MetadataKind::InformationRegisterRef),
            MdoType::AccumulationRegister => Some(MetadataKind::AccumulationRegisterRef),
            MdoType::AccountingRegister => Some(MetadataKind::AccountingRegisterRef),
            MdoType::CalculationRegister => Some(MetadataKind::CalculationRegisterRef),
            _ => None,
        }
    }

    /// The selection of the objects of `mdo_type`, for the kinds whose selection answers the
    /// members of a reference.
    pub fn selection_kind_for(mdo_type: MdoType) -> Option<Self> {
        Self::selection_type_names(mdo_type).map(|_| MetadataKind::Selection { parent: mdo_type })
    }

    const SELECTION_TYPE_NAMES: &'static [(MdoType, &'static str, &'static str)] = &[
        (MdoType::Catalog, "СправочникВыборка", "CatalogSelection"),
        (MdoType::Document, "ДокументВыборка", "DocumentSelection"),
        (MdoType::Task, "ЗадачаВыборка", "TaskSelection"),
        (MdoType::BusinessProcess, "БизнесПроцессВыборка", "BusinessProcessSelection"),
        (MdoType::ExchangePlan, "ПланОбменаВыборка", "ExchangePlanSelection"),
        (MdoType::ChartOfAccounts, "ПланСчетовВыборка", "ChartOfAccountsSelection"),
        (
            MdoType::ChartOfCharacteristicTypes,
            "ПланВидовХарактеристикВыборка",
            "ChartOfCharacteristicTypesSelection",
        ),
        (
            MdoType::ChartOfCalculationTypes,
            "ПланВидовРасчетаВыборка",
            "ChartOfCalculationTypesSelection",
        ),
    ];

    /// Both spellings of the platform type behind [`Self::Selection`].
    pub fn selection_type_names(mdo_type: MdoType) -> Option<(&'static str, &'static str)> {
        Self::SELECTION_TYPE_NAMES
            .iter()
            .find(|(kind, _, _)| *kind == mdo_type)
            .map(|&(_, ru, en)| (ru, en))
    }

    /// Canonical Russian spelling for a generic platform selection type name (RU or EN, case-folded).
    pub fn canonical_selection_type_name(name: &str) -> Option<&'static str> {
        Self::SELECTION_TYPE_NAMES
            .iter()
            .find(|&&(_, ru, en)| {
                stdx::case::eq_ignore_case(name, ru) || name.eq_ignore_ascii_case(en)
            })
            .map(|&(_, ru, _)| ru)
    }

    /// Whether `name` is one of the generic platform selection type names (RU or EN, case-folded).
    pub fn is_selection_type_name(name: &str) -> bool {
        Self::canonical_selection_type_name(name).is_some()
    }

    pub fn record_set_kind_for(mdo_type: MdoType) -> Option<Self> {
        match mdo_type {
            MdoType::InformationRegister => Some(MetadataKind::InformationRegisterRecordSet),
            MdoType::AccumulationRegister => Some(MetadataKind::AccumulationRegisterRecordSet),
            MdoType::AccountingRegister => Some(MetadataKind::AccountingRegisterRecordSet),
            MdoType::CalculationRegister => Some(MetadataKind::CalculationRegisterRecordSet),
            _ => None,
        }
    }

    pub fn ref_mdo_type(self) -> Option<MdoType> {
        match self {
            Self::CatalogRef => Some(MdoType::Catalog),
            Self::DocumentRef => Some(MdoType::Document),
            Self::EnumRef => Some(MdoType::Enum),
            Self::TaskRef => Some(MdoType::Task),
            Self::BusinessProcessRef => Some(MdoType::BusinessProcess),
            Self::ExchangePlanRef => Some(MdoType::ExchangePlan),
            Self::ChartOfAccountsRef => Some(MdoType::ChartOfAccounts),
            Self::ChartOfCharacteristicTypesRef => Some(MdoType::ChartOfCharacteristicTypes),
            Self::ChartOfCalculationTypesRef => Some(MdoType::ChartOfCalculationTypes),
            Self::InformationRegisterRef => Some(MdoType::InformationRegister),
            Self::AccumulationRegisterRef => Some(MdoType::AccumulationRegister),
            Self::AccountingRegisterRef => Some(MdoType::AccountingRegister),
            Self::CalculationRegisterRef => Some(MdoType::CalculationRegister),
            _ => None,
        }
    }

    pub fn object_mdo_type(self) -> Option<MdoType> {
        match self {
            Self::CatalogObject => Some(MdoType::Catalog),
            Self::DocumentObject => Some(MdoType::Document),
            Self::TaskObject => Some(MdoType::Task),
            Self::BusinessProcessObject => Some(MdoType::BusinessProcess),
            Self::DataProcessorObject => Some(MdoType::DataProcessor),
            Self::ReportObject => Some(MdoType::Report),
            Self::ExternalDataProcessorObject => Some(MdoType::ExternalDataProcessor),
            Self::ExternalReportObject => Some(MdoType::ExternalReport),
            Self::ExchangePlanObject => Some(MdoType::ExchangePlan),
            Self::ChartOfAccountsObject => Some(MdoType::ChartOfAccounts),
            Self::ChartOfCharacteristicTypesObject => Some(MdoType::ChartOfCharacteristicTypes),
            Self::ChartOfCalculationTypesObject => Some(MdoType::ChartOfCalculationTypes),
            _ => None,
        }
    }

    /// Owning metadata family for any `MetadataKind` (refs, objects, register record
    /// sets/records/managers, constants, queues, and child tabular-section/register parts).
    pub fn owner_mdo_type(self) -> MdoType {
        if let Some(mdo) = self.ref_mdo_type().or_else(|| self.object_mdo_type()) {
            return mdo;
        }
        match self {
            Self::InformationRegisterRecordManager
            | Self::InformationRegisterRecordSet
            | Self::InformationRegisterRecord => MdoType::InformationRegister,
            Self::AccumulationRegisterRecordSet | Self::AccumulationRegisterRecord => {
                MdoType::AccumulationRegister
            }
            Self::AccountingRegisterRecordSet | Self::AccountingRegisterRecord => {
                MdoType::AccountingRegister
            }
            Self::CalculationRegisterRecordSet | Self::CalculationRegisterRecord => {
                MdoType::CalculationRegister
            }
            Self::ConstantValueManager => MdoType::Constant,
            Self::QueueMessage => MdoType::Queue,
            Self::TabularSection { parent }
            | Self::TabularSectionRow { parent }
            | Self::RegisterDimension { parent }
            | Self::RegisterResource { parent }
            | Self::RegisterAttribute { parent }
            | Self::RegisterFilter { parent }
            | Self::Selection { parent } => parent,
            Self::CatalogRef
            | Self::CatalogObject
            | Self::DocumentRef
            | Self::DocumentObject
            | Self::EnumRef
            | Self::TaskRef
            | Self::TaskObject
            | Self::BusinessProcessRef
            | Self::BusinessProcessObject
            | Self::DataProcessorObject
            | Self::ReportObject
            | Self::ExternalDataProcessorObject
            | Self::ExternalReportObject
            | Self::ExchangePlanRef
            | Self::ExchangePlanObject
            | Self::ChartOfAccountsRef
            | Self::ChartOfAccountsObject
            | Self::ChartOfCharacteristicTypesRef
            | Self::ChartOfCharacteristicTypesObject
            | Self::ChartOfCalculationTypesRef
            | Self::ChartOfCalculationTypesObject
            | Self::InformationRegisterRef
            | Self::AccumulationRegisterRef
            | Self::AccountingRegisterRef
            | Self::CalculationRegisterRef => {
                unreachable!("handled by ref_mdo_type / object_mdo_type")
            }
        }
    }

    pub fn platform_prefix(self) -> Option<&'static str> {
        match self {
            Self::CatalogObject => Some("CatalogObject"),
            Self::CatalogRef => Some("CatalogRef"),
            Self::DocumentObject => Some("DocumentObject"),
            Self::DocumentRef => Some("DocumentRef"),
            Self::EnumRef => Some("EnumRef"),
            Self::TaskRef => Some("TaskRef"),
            Self::TaskObject => Some("TaskObject"),
            Self::BusinessProcessRef => Some("BusinessProcessRef"),
            Self::BusinessProcessObject => Some("BusinessProcessObject"),
            Self::DataProcessorObject => Some("DataProcessorObject"),
            Self::ReportObject => Some("ReportObject"),
            Self::ExchangePlanRef => Some("ExchangePlanRef"),
            Self::ExchangePlanObject => Some("ExchangePlanObject"),
            Self::ChartOfAccountsRef => Some("ChartOfAccountsRef"),
            Self::ChartOfAccountsObject => Some("ChartOfAccountsObject"),
            Self::ChartOfCharacteristicTypesRef => Some("ChartOfCharacteristicTypesRef"),
            Self::ChartOfCharacteristicTypesObject => Some("ChartOfCharacteristicTypesObject"),
            Self::ChartOfCalculationTypesRef => Some("ChartOfCalculationTypesRef"),
            Self::ChartOfCalculationTypesObject => Some("ChartOfCalculationTypesObject"),
            Self::InformationRegisterRecordManager => Some("InformationRegisterRecordManager"),
            Self::InformationRegisterRecordSet => Some("InformationRegisterRecordSet"),
            Self::AccumulationRegisterRecordSet => Some("AccumulationRegisterRecordSet"),
            Self::AccountingRegisterRecordSet => Some("AccountingRegisterRecordSet"),
            Self::CalculationRegisterRecordSet => Some("CalculationRegisterRecordSet"),
            Self::InformationRegisterRecord => Some("InformationRegisterRecord"),
            Self::AccumulationRegisterRecord => Some("AccumulationRegisterRecord"),
            Self::AccountingRegisterRecord => Some("AccountingRegisterRecord"),
            Self::CalculationRegisterRecord => Some("CalculationRegisterRecord"),
            Self::ConstantValueManager => Some("ConstantValueManager"),
            Self::QueueMessage => Some("QueueMessage"),
            Self::Selection { parent } => Self::selection_type_names(parent).map(|(_, en)| en),
            // The platform corpus keys an external object's members under the bare
            // type, not under a dotted `<Kind>.<Name>` prefix: see `bare_platform_type`.
            Self::ExternalDataProcessorObject
            | Self::ExternalReportObject
            | Self::InformationRegisterRef
            | Self::AccumulationRegisterRef
            | Self::AccountingRegisterRef
            | Self::CalculationRegisterRef
            | Self::RegisterDimension { .. }
            | Self::RegisterResource { .. }
            | Self::RegisterAttribute { .. }
            | Self::RegisterFilter { .. }
            | Self::TabularSection { .. }
            | Self::TabularSectionRow { .. } => None,
        }
    }

    /// The platform type whose methods and properties this kind carries when it
    /// has no manager prefix. An external object's corpus entries have a bare
    /// `type_name` (`ExternalDataProcessor`), so the prefix index never lists them.
    pub fn bare_platform_type(self) -> Option<&'static str> {
        self.bare_platform_type_names().map(|(_, en)| en)
    }

    /// Both spellings of [`Self::bare_platform_type`]: what the corpus writes as
    /// the type of that type's own self-returning members (`ЭтотОбъект`).
    pub fn bare_platform_type_names(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::ExternalDataProcessorObject => {
                Some(("ВнешняяОбработка", "ExternalDataProcessor"))
            }
            Self::ExternalReportObject => Some(("ВнешнийОтчет", "ExternalReport")),
            _ => None,
        }
    }

    pub fn scalar_platform_key(self) -> Option<&'static str> {
        match self {
            Self::RegisterFilter { .. } => Some("Filter"),
            _ => None,
        }
    }

    pub fn display_label(self, locale: stdx::Locale) -> &'static str {
        use stdx::Locale;
        match (self, locale) {
            (Self::CatalogRef, Locale::Ru) => "СправочникСсылка",
            (Self::CatalogRef, Locale::En) => "CatalogRef",
            (Self::CatalogObject, Locale::Ru) => "СправочникОбъект",
            (Self::CatalogObject, Locale::En) => "CatalogObject",
            (Self::DocumentRef, Locale::Ru) => "ДокументСсылка",
            (Self::DocumentRef, Locale::En) => "DocumentRef",
            (Self::DocumentObject, Locale::Ru) => "ДокументОбъект",
            (Self::DocumentObject, Locale::En) => "DocumentObject",
            (Self::EnumRef, Locale::Ru) => "ПеречислениеСсылка",
            (Self::EnumRef, Locale::En) => "EnumRef",
            (Self::TaskRef, Locale::Ru) => "ЗадачаСсылка",
            (Self::TaskRef, Locale::En) => "TaskRef",
            (Self::TaskObject, Locale::Ru) => "ЗадачаОбъект",
            (Self::TaskObject, Locale::En) => "TaskObject",
            (Self::BusinessProcessRef, Locale::Ru) => "БизнесПроцессСсылка",
            (Self::BusinessProcessRef, Locale::En) => "BusinessProcessRef",
            (Self::BusinessProcessObject, Locale::Ru) => "БизнесПроцессОбъект",
            (Self::BusinessProcessObject, Locale::En) => "BusinessProcessObject",
            (Self::DataProcessorObject, Locale::Ru) => "ОбработкаОбъект",
            (Self::DataProcessorObject, Locale::En) => "DataProcessorObject",
            (Self::ReportObject, Locale::Ru) => "ОтчетОбъект",
            (Self::ReportObject, Locale::En) => "ReportObject",
            (Self::ExternalDataProcessorObject, Locale::Ru) => "ВнешняяОбработкаОбъект",
            (Self::ExternalDataProcessorObject, Locale::En) => "ExternalDataProcessorObject",
            (Self::ExternalReportObject, Locale::Ru) => "ВнешнийОтчетОбъект",
            (Self::ExternalReportObject, Locale::En) => "ExternalReportObject",
            (Self::ConstantValueManager, Locale::Ru) => "КонстантаМенеджерЗначения",
            (Self::ConstantValueManager, Locale::En) => "ConstantValueManager",
            (Self::ExchangePlanRef, Locale::Ru) => "ПланОбменаСсылка",
            (Self::ExchangePlanRef, Locale::En) => "ExchangePlanRef",
            (Self::ExchangePlanObject, Locale::Ru) => "ПланОбменаОбъект",
            (Self::ExchangePlanObject, Locale::En) => "ExchangePlanObject",
            (Self::ChartOfAccountsRef, Locale::Ru) => "ПланСчетовСсылка",
            (Self::ChartOfAccountsRef, Locale::En) => "ChartOfAccountsRef",
            (Self::ChartOfAccountsObject, Locale::Ru) => "ПланСчетовОбъект",
            (Self::ChartOfAccountsObject, Locale::En) => "ChartOfAccountsObject",
            (Self::ChartOfCharacteristicTypesRef, Locale::Ru) => "ПланВидовХарактеристикСсылка",
            (Self::ChartOfCharacteristicTypesRef, Locale::En) => "ChartOfCharacteristicTypesRef",
            (Self::ChartOfCharacteristicTypesObject, Locale::Ru) => "ПланВидовХарактеристикОбъект",
            (Self::ChartOfCharacteristicTypesObject, Locale::En) => {
                "ChartOfCharacteristicTypesObject"
            }
            (Self::ChartOfCalculationTypesRef, Locale::Ru) => "ПланВидовРасчетаСсылка",
            (Self::ChartOfCalculationTypesRef, Locale::En) => "ChartOfCalculationTypesRef",
            (Self::ChartOfCalculationTypesObject, Locale::Ru) => "ПланВидовРасчетаОбъект",
            (Self::ChartOfCalculationTypesObject, Locale::En) => "ChartOfCalculationTypesObject",
            (Self::InformationRegisterRef, Locale::Ru) => "РегистрСведенийКлючЗаписи",
            (Self::InformationRegisterRef, Locale::En) => "InformationRegisterRef",
            (Self::InformationRegisterRecordManager, Locale::Ru) => "РегистрСведенийМенеджерЗаписи",
            (Self::InformationRegisterRecordManager, Locale::En) => {
                "InformationRegisterRecordManager"
            }
            (Self::InformationRegisterRecordSet, Locale::Ru) => "РегистрСведенийНаборЗаписей",
            (Self::InformationRegisterRecordSet, Locale::En) => "InformationRegisterRecordSet",
            (Self::InformationRegisterRecord, Locale::Ru) => "РегистрСведенийЗапись",
            (Self::InformationRegisterRecord, Locale::En) => "InformationRegisterRecord",
            (Self::AccumulationRegisterRef, Locale::Ru) => "РегистрНакопленияКлючЗаписи",
            (Self::AccumulationRegisterRef, Locale::En) => "AccumulationRegisterRef",
            (Self::AccumulationRegisterRecordSet, Locale::Ru) => "РегистрНакопленияНаборЗаписей",
            (Self::AccumulationRegisterRecordSet, Locale::En) => "AccumulationRegisterRecordSet",
            (Self::AccumulationRegisterRecord, Locale::Ru) => "РегистрНакопленияЗапись",
            (Self::AccumulationRegisterRecord, Locale::En) => "AccumulationRegisterRecord",
            (Self::AccountingRegisterRef, Locale::Ru) => "РегистрБухгалтерииКлючЗаписи",
            (Self::AccountingRegisterRef, Locale::En) => "AccountingRegisterRef",
            (Self::AccountingRegisterRecordSet, Locale::Ru) => "РегистрБухгалтерииНаборЗаписей",
            (Self::AccountingRegisterRecordSet, Locale::En) => "AccountingRegisterRecordSet",
            (Self::AccountingRegisterRecord, Locale::Ru) => "РегистрБухгалтерииЗапись",
            (Self::AccountingRegisterRecord, Locale::En) => "AccountingRegisterRecord",
            (Self::CalculationRegisterRef, Locale::Ru) => "РегистрРасчётаКлючЗаписи",
            (Self::CalculationRegisterRef, Locale::En) => "CalculationRegisterRef",
            (Self::CalculationRegisterRecordSet, Locale::Ru) => "РегистрРасчетаНаборЗаписей",
            (Self::CalculationRegisterRecordSet, Locale::En) => "CalculationRegisterRecordSet",
            (Self::CalculationRegisterRecord, Locale::Ru) => "РегистрРасчетаЗапись",
            (Self::CalculationRegisterRecord, Locale::En) => "CalculationRegisterRecord",
            (Self::QueueMessage, Locale::Ru) => "ОчередьСообщение",
            (Self::QueueMessage, Locale::En) => "QueueMessage",
            (Self::RegisterDimension { .. }, Locale::Ru) => "Измерение",
            (Self::RegisterDimension { .. }, Locale::En) => "Dimension",
            (Self::RegisterResource { .. }, Locale::Ru) => "Ресурс",
            (Self::RegisterResource { .. }, Locale::En) => "Resource",
            (Self::RegisterAttribute { .. }, Locale::Ru) => "Реквизит",
            (Self::RegisterAttribute { .. }, Locale::En) => "Attribute",
            (Self::RegisterFilter { .. }, Locale::Ru) => "Отбор",
            (Self::RegisterFilter { .. }, Locale::En) => "Filter",
            (Self::TabularSection { .. }, Locale::Ru) => "ТабличнаяЧасть",
            (Self::TabularSection { .. }, Locale::En) => "TabularSection",
            (Self::TabularSectionRow { .. }, Locale::Ru) => "СтрокаТабличнойЧасти",
            (Self::TabularSectionRow { .. }, Locale::En) => "TabularSectionRow",
            (Self::Selection { parent }, Locale::Ru) => {
                Self::selection_type_names(parent).map_or("Выборка", |(ru, _)| ru)
            }
            (Self::Selection { parent }, Locale::En) => {
                Self::selection_type_names(parent).map_or("Selection", |(_, en)| en)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LiteralValue {
    Number(Box<str>),
    String(Box<str>),
    Boolean(bool),
    Undefined,
    Null,
    Date(Box<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExprRef(pub(crate) u32);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Projection {
    pub fields: Arc<[ProjectionField]>,
    pub origin: ProjectionOrigin,
    pub raw_sdbl_types: Option<Arc<[crate::facet::SdblTypeShadowFacet]>>,
}

impl Projection {
    pub fn new(
        fields: Arc<[ProjectionField]>,
        origin: ProjectionOrigin,
        raw_sdbl_types: Option<Arc<[crate::facet::SdblTypeShadowFacet]>>,
    ) -> Self {
        Self { fields, origin, raw_sdbl_types }
    }
}

impl ProjectionField {
    pub fn new(name: Name, ty: TypeId, source: ProjectionFieldSource) -> Self {
        Self { name, ty, source }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ProjectionField {
    pub name: Name,
    pub ty: TypeId,
    pub source: ProjectionFieldSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ProjectionOrigin {
    SdblQuery,
    FormAttribute,
    ValueTableLiteral,
    StructureLiteral,
    DocComment,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ProjectionFieldSource {
    Column,
    Cast,
    Aggregate,
    Derived,
    StructureLiteral,
    DocComment,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TypeOrigin {
    BslLiteral,
    SdblCast,
    DocComment,
    FormAttribute,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TypeKind {
    #[default]
    Unknown,
    Never,
    Any,

    Number(NumberFacet),
    String(StringFacet),
    Date(DateFacet),
    Boolean,
    Null,
    Undefined,
    Uuid,

    Array(ArrayFacet),
    Map(MapFacet),
    Structure(StructureFacet),
    ValueList(Option<TypeId>),
    ValueTable(TableFacet),
    ValueTableRow(TableFacet),

    MetadataRef(MetaRefFacet),
    AnyMetadataRef {
        mdo_type: MdoType,
    },
    MetadataReferenceCollection(MetadataReferenceKind),
    MetadataReference {
        kind: MetadataReferenceKind,
        name: Name,
    },
    /// A manager-backed collection of the configuration metadata root
    /// (`Метаданные.Справочники`): the platform's `КоллекцияОбъектовМетаданных`,
    /// remembering which kind its elements are. The bare platform type forgets it,
    /// and with it every check below `Метаданные.Справочники.X`.
    MetadataObjectCollection(MdoType),
    AnyRef,
    MetadataObject(MetaObjFacet),
    TabularSection {
        parent: MetaRefFacet,
        name: Name,
    },
    TabularSectionRow {
        parent: MetaRefFacet,
        name: Name,
    },

    RegisterDimension {
        parent: MetaRefFacet,
        name: Name,
    },
    RegisterResource {
        parent: MetaRefFacet,
        name: Name,
    },
    RegisterAttribute {
        parent: MetaRefFacet,
        name: Name,
    },
    RegisterFilter {
        parent: MetaRefFacet,
    },
    Attribute {
        parent: MetaRefFacet,
        name: Name,
    },

    FormData {
        kind: FormDataFacet,
        underlying: Option<MdoRefFacet>,
    },
    FormControl {
        kind: FormElementFacet,
        binding: Option<FormBindingFacet>,
    },
    ThisObject {
        config_id: ConfigId,
        owner: MdoRefFacet,
    },
    ThisManager {
        config_id: ConfigId,
        owner: MdoRefFacet,
    },

    CommonModule(CommonModuleFacet),

    PlatformObject(PlatformObjectFacet),
    ValueStorage,
    TypeDescriptor,

    Union(Arc<[TypeId]>),

    ManagerCollection(MdoType),
    ObjectManager(ManagerFacet),

    Function(FunctionFacet),

    QueryResult(ProjectionFacet),
    QueryResultSelection(ProjectionFacet),
    QueryBatchResult {
        per_query: Arc<[Option<Arc<Projection>>]>,
    },
    Query {
        projections: Arc<[Option<Arc<Projection>>]>,
    },
}
