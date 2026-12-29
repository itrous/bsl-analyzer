use crate::DiagnosticsContext;
use stdx::case::CaseExt;
const PLATFORM_EVENT_HANDLERS: &[&str] = &[
    "передзаписью",
    "beforewrite",
    "призаписи",
    "onwrite",
    "передудалением",
    "beforedelete",
    "прикопировании",
    "oncopy",
    "обработказаполнения",
    "filling",
    "обработкапроверкизаполнения",
    "fillcheckprocessing",
    "присозданииобъекта",
    "onobjectcreate",
    "приустановкеновогономера",
    "onsetnewnumber",
    "приустановкеновогокода",
    "onsetnewcode",
    "обработкапроведения",
    "posting",
    "обработкаудаленияпроведения",
    "undoposting",
    "обработкаполученияданныхвыбора",
    "choicedatagetprocessing",
    "обработкаполученияформы",
    "formgetprocessing",
    "обработкаполученияпредставления",
    "presentationgetprocessing",
    "обработкаполученияполейпредставления",
    "presentationfieldsgetprocessing",
    "обработкакоманды",
    "commandprocessing",
];

// Application-family event handlers the platform invokes with no local call site,
// so `UnusedLocalMethod` must exempt them — but each set is gated to the module kind
// that actually exposes it (see the call site). The sets are scoped narrowly on
// purpose: a name absent here is at most a residual false positive, while a name
// exempted in a module that does NOT invoke it would mask a real unused method.

/// Start/exit hooks present in every application-family module, including the
/// non-interactive external-connection module.
const APP_RUN_LIFECYCLE_HANDLERS: &[&str] =
    &["приначалеработысистемы", "onstart", "призавершенииработысистемы", "onexit"];

/// Interactive start/exit hooks (a cancellable "before" phase) — managed and
/// ordinary application modules, but NOT the non-interactive external connection.
const APP_INTERACTIVE_LIFECYCLE_HANDLERS: &[&str] =
    &["передначаломработысистемы", "beforestart", "передзавершениемработысистемы", "beforeexit"];

/// External-event hook — managed and ordinary application modules.
const APP_EXTERNAL_EVENT_HANDLERS: &[&str] =
    &["обработкавнешнегособытия", "externaleventprocessing"];

/// Interaction-system, global-search and navigation hooks exposed ONLY by the
/// managed application module. Russian-only: the canonical English spellings of
/// these newer handlers are not asserted here, so English-spelled code keeps a
/// residual FP rather than risk minting a wrong alias.
const MANAGED_APP_UI_HANDLERS: &[&str] = &[
    "обработкаполученияформывыборапользователейсистемывзаимодействия",
    "приглобальномпоиске",
    "привыборерезультатаглобальногопоиска",
    "привыборедействиярезультатаглобальногопоиска",
    "обработкапереходапонавигационнойссылке",
    "приизменениидоступностиосновногосервера",
];

/// Result composition — exposed only by the object module of a report, ordinary or
/// external (ERF). Gated for the same reason as the application-family sets: a name
/// exempted where the platform never invokes it masks a genuinely unused method. A
/// catalog's object module is also an `ObjectModule`, so the module kind alone is not
/// enough — the owning metadata object decides.
const REPORT_OBJECT_MODULE_HANDLERS: &[&str] = &["прикомпоновкерезультата", "oncomposeresult"];

/// Load, save and description events - exposed only by the manager module of a settings
/// storage. Russian-only for the same reason as the managed-application UI hooks above: the
/// English spellings are not asserted here.
const SETTINGS_STORAGE_MANAGER_MODULE_HANDLERS: &[&str] = &[
    "обработказагрузки",
    "обработкасохранения",
    "обработкаполученияописания",
    "обработкаустановкиописания",
];

/// Execution events, exposed only by the object module of a task.
const TASK_OBJECT_MODULE_HANDLERS: &[&str] = &[
    "передвыполнением",
    "beforeexecute",
    "перединтерактивнымвыполнением",
    "beforeexecuteinteractively",
    "привыполнении",
    "onexecute",
    "обработкапроверкивыполнения",
    "oncheckexecutionprocessing",
];

/// Interactive activation, exposed by the object modules of a task and a business process.
const INTERACTIVE_ACTIVATION_HANDLERS: &[&str] =
    &["обработкаинтерактивнойактивации", "interactiveactivationprocessing"];

/// Data exchange events, exposed only by the object module of an exchange plan.
const EXCHANGE_PLAN_OBJECT_MODULE_HANDLERS: &[&str] = &[
    "передначаломотправкиданныхглавному",
    "beforebeginsenddatatomaster",
    "передначаломотправкиданныхподчиненному",
    "beforebeginsenddatatoslave",
    "передсозданиемначальногообраза",
    "beforecreateinitialimage",
    "приавтоматическомсозданииновогоузла",
    "onautocreatenewnode",
    "приотправкеданныхглавному",
    "onsenddatatomaster",
    "приотправкеданныхподчиненному",
    "onsenddatatoslave",
    "приотправкеданныхузлаподчиненному",
    "onsendnodedatatoslave",
    "приполученииданныхотглавного",
    "onreceivedatafrommaster",
    "приполученииданныхотподчиненного",
    "onreceivedatafromslave",
    "приполученииданныхузлаотглавного",
    "onreceivenodedatafrommaster",
];

/// Restoring an object from a data history version, exposed by the modules of the data itself.
const DATA_HISTORY_OBJECT_HANDLERS: &[&str] =
    &["обработкаформированияповерсииисторииданных", "generatefromdatahistoryversionprocessing"];

/// Reaction to written data history versions, exposed by the manager modules of the same kinds.
const DATA_HISTORY_MANAGER_HANDLERS: &[&str] =
    &["обработкапослезаписиверсийисторииданных", "afterwritedatahistoryversionsprocessing"];

/// The module the platform is looking at: its kind plus the metadata object that owns it.
/// Both facts together decide which events can be raised here at all.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ModuleOwner {
    pub module_type: bsl_metadata::ModuleType,
    pub mdo_type: Option<bsl_metadata::MdoType>,
    /// A settings storage has no `MdoType`, so `mdo_type` cannot tell it from an owner that
    /// was not found.
    // shortcut: path-based while SettingsStorage has no MdoType; drop once ModuleMetadata carries it
    pub is_settings_storage: bool,
}

impl ModuleOwner {
    pub(crate) fn new(ctx: &DiagnosticsContext, metadata: &hir::ModuleMetadata) -> Self {
        Self {
            module_type: metadata.module_type,
            mdo_type: metadata.mdo.as_ref().map(|mdo| mdo.mdo_type),
            is_settings_storage: metadata.module_type == bsl_metadata::ModuleType::ManagerModule
                && ctx.file_path().is_some_and(|path| {
                    bsl_metadata::module_path::is_settings_storage_manager_module(
                        &path.replace('\\', "/"),
                    )
                }),
        }
    }

    /// The events only this kind of object raises in this kind of module.
    fn own_events(self) -> &'static [&'static [&'static str]] {
        use bsl_metadata::{MdoType, ModuleType};

        let Some(mdo_type) = self.mdo_type else {
            return &[];
        };
        match (self.module_type, mdo_type) {
            (ModuleType::ObjectModule, MdoType::Task) => &[
                TASK_OBJECT_MODULE_HANDLERS,
                INTERACTIVE_ACTIVATION_HANDLERS,
                DATA_HISTORY_OBJECT_HANDLERS,
            ],
            (ModuleType::ObjectModule, MdoType::BusinessProcess) => {
                &[INTERACTIVE_ACTIVATION_HANDLERS, DATA_HISTORY_OBJECT_HANDLERS]
            }
            (ModuleType::ObjectModule, MdoType::ExchangePlan) => {
                &[EXCHANGE_PLAN_OBJECT_MODULE_HANDLERS, DATA_HISTORY_OBJECT_HANDLERS]
            }
            (
                ModuleType::ObjectModule,
                MdoType::Catalog
                | MdoType::Document
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCalculationTypes,
            )
            | (ModuleType::RecordSetModule, MdoType::InformationRegister)
            | (ModuleType::ValueManagerModule, MdoType::Constant) => {
                &[DATA_HISTORY_OBJECT_HANDLERS]
            }
            (
                ModuleType::ManagerModule,
                MdoType::Catalog
                | MdoType::Document
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCalculationTypes
                | MdoType::BusinessProcess
                | MdoType::Task
                | MdoType::ExchangePlan
                | MdoType::InformationRegister
                | MdoType::Constant,
            ) => &[DATA_HISTORY_MANAGER_HANDLERS],
            _ => &[],
        }
    }

    pub(crate) fn is_report_object_module(self) -> bool {
        self.module_type == bsl_metadata::ModuleType::ObjectModule
            && matches!(
                self.mdo_type,
                Some(bsl_metadata::MdoType::Report | bsl_metadata::MdoType::ExternalReport)
            )
    }
}

/// Event handlers the platform invokes in the session module.
const SESSION_MODULE_EVENT_HANDLERS: &[&str] =
    &["установкапараметровсеанса", "sessionparameterssetting"];

pub fn is_platform_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    PLATFORM_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_managed_application_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    is_ordinary_application_module_event_handler(&lower)
        || MANAGED_APP_UI_HANDLERS.contains(&lower.as_str())
}

pub fn is_ordinary_application_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    APP_RUN_LIFECYCLE_HANDLERS.contains(&lower.as_str())
        || APP_INTERACTIVE_LIFECYCLE_HANDLERS.contains(&lower.as_str())
        || APP_EXTERNAL_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_external_connection_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    APP_RUN_LIFECYCLE_HANDLERS.contains(&lower.as_str())
}

pub fn is_report_object_module_event_handler(name: &str, owner: ModuleOwner) -> bool {
    if !owner.is_report_object_module() {
        return false;
    }

    let lower = name.fold_lower();
    REPORT_OBJECT_MODULE_HANDLERS.contains(&lower.as_str())
}

/// An event raised only for some kinds of metadata objects: task execution, data exchange,
/// data history.
pub fn is_event_handler_of_owner(name: &str, owner: ModuleOwner) -> bool {
    let events = owner.own_events();
    if events.is_empty() {
        return false;
    }

    let lower = name.fold_lower();
    events.iter().any(|names| names.contains(&lower.as_str()))
}

pub fn is_settings_storage_manager_module_event_handler(name: &str, owner: ModuleOwner) -> bool {
    if owner.module_type != bsl_metadata::ModuleType::ManagerModule || !owner.is_settings_storage {
        return false;
    }

    let lower = name.fold_lower();
    SETTINGS_STORAGE_MANAGER_MODULE_HANDLERS.contains(&lower.as_str())
}

pub fn is_session_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    SESSION_MODULE_EVENT_HANDLERS.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_object_module_handlers() {
        assert!(is_platform_event_handler("ПередЗаписью"));
        assert!(is_platform_event_handler("BeforeWrite"));
        assert!(is_platform_event_handler("ПриЗаписи"));
        assert!(is_platform_event_handler("OnWrite"));
        assert!(is_platform_event_handler("ПередУдалением"));
        assert!(is_platform_event_handler("BeforeDelete"));
        assert!(is_platform_event_handler("ПриКопировании"));
        assert!(is_platform_event_handler("OnCopy"));
        assert!(is_platform_event_handler("ОбработкаЗаполнения"));
        assert!(is_platform_event_handler("Filling"));
        assert!(is_platform_event_handler("ОбработкаПроверкиЗаполнения"));
        assert!(is_platform_event_handler("FillCheckProcessing"));
        assert!(is_platform_event_handler("ПриСозданииОбъекта"));
        assert!(is_platform_event_handler("OnObjectCreate"));
        assert!(is_platform_event_handler("ПриУстановкеНовогоНомера"));
        assert!(is_platform_event_handler("OnSetNewNumber"));
        assert!(is_platform_event_handler("ПриУстановкеНовогоКода"));
        assert!(is_platform_event_handler("OnSetNewCode"));
        assert!(is_platform_event_handler("ОбработкаПроведения"));
        assert!(is_platform_event_handler("Posting"));
        assert!(is_platform_event_handler("ОбработкаУдаленияПроведения"));
        assert!(is_platform_event_handler("UndoPosting"));
    }

    fn owner(
        module_type: bsl_metadata::ModuleType,
        mdo_type: Option<bsl_metadata::MdoType>,
    ) -> ModuleOwner {
        ModuleOwner { module_type, mdo_type, is_settings_storage: false }
    }

    #[test]
    fn events_of_a_metadata_kind_belong_to_its_module_only() {
        use bsl_metadata::{MdoType, ModuleType};

        let object = |mdo_type| owner(ModuleType::ObjectModule, Some(mdo_type));
        let manager = |mdo_type| owner(ModuleType::ManagerModule, Some(mdo_type));
        let task = object(MdoType::Task);
        let process = object(MdoType::BusinessProcess);
        let plan = object(MdoType::ExchangePlan);
        let catalog = object(MdoType::Catalog);
        let register = owner(ModuleType::RecordSetModule, Some(MdoType::InformationRegister));
        let constant = owner(ModuleType::ValueManagerModule, Some(MdoType::Constant));

        let history = [task, process, plan, catalog, register, constant];
        let cases: [(&str, &str, &[ModuleOwner]); 6] = [
            ("ПередВыполнением", "BeforeExecute", &[task]),
            ("ОбработкаПроверкиВыполнения", "OnCheckExecutionProcessing", &[task]),
            (
                "ОбработкаИнтерактивнойАктивации",
                "InteractiveActivationProcessing",
                &[task, process],
            ),
            ("ПриОтправкеДанныхПодчиненному", "OnSendDataToSlave", &[plan]),
            ("ПриПолученииДанныхОтГлавного", "OnReceiveDataFromMaster", &[plan]),
            (
                "ОбработкаФормированияПоВерсииИсторииДанных",
                "GenerateFromDataHistoryVersionProcessing",
                &history,
            ),
        ];
        let others = [
            manager(MdoType::Task),
            object(MdoType::DataProcessor),
            owner(ModuleType::ObjectModule, None),
            owner(ModuleType::RecordSetModule, Some(MdoType::AccumulationRegister)),
        ];
        for (ru, en, owners) in cases {
            for name in [ru, en, &ru.to_uppercase()] {
                for module in history {
                    let expected = owners.contains(&module);
                    assert_eq!(is_event_handler_of_owner(name, module), expected, "{name}");
                }
                assert!(others.iter().all(|&other| !is_event_handler_of_owner(name, other)));
            }
            assert!(!is_platform_event_handler(ru));
        }

        for name in
            ["ОбработкаПослеЗаписиВерсийИсторииДанных", "AfterWriteDataHistoryVersionsProcessing"]
        {
            assert!(is_event_handler_of_owner(name, manager(MdoType::Task)));
            assert!(is_event_handler_of_owner(name, manager(MdoType::InformationRegister)));
            assert!(!is_event_handler_of_owner(name, manager(MdoType::Report)));
            assert!(!is_event_handler_of_owner(name, task));
        }
        assert!(!is_event_handler_of_owner("Забытая", task));
    }

    #[test]
    fn test_report_object_module_handlers() {
        let report =
            owner(bsl_metadata::ModuleType::ObjectModule, Some(bsl_metadata::MdoType::Report));

        assert!(is_report_object_module_event_handler("ПриКомпоновкеРезультата", report));
        assert!(is_report_object_module_event_handler("OnComposeResult", report));
        assert!(is_report_object_module_event_handler("прикомпоновкерезультата", report));
        assert!(!is_report_object_module_event_handler("МойМетод", report));

        assert!(is_platform_event_handler("ОбработкаПроверкиЗаполнения"));
        assert!(is_platform_event_handler("FillCheckProcessing"));

        assert!(!is_platform_event_handler("ПриКомпоновкеРезультата"));
        assert!(!is_platform_event_handler("OnComposeResult"));
    }

    #[test]
    fn test_report_handler_is_exempt_for_external_reports() {
        let external_report = owner(
            bsl_metadata::ModuleType::ObjectModule,
            Some(bsl_metadata::MdoType::ExternalReport),
        );

        assert!(is_report_object_module_event_handler("ПриКомпоновкеРезультата", external_report));
        assert!(is_report_object_module_event_handler("OnComposeResult", external_report));
        assert!(is_report_object_module_event_handler("прикомпоновкерезультата", external_report));
        assert!(!is_report_object_module_event_handler("МойМетод", external_report));
    }

    #[test]
    fn test_report_handler_not_exempt_for_other_owners() {
        let catalog =
            owner(bsl_metadata::ModuleType::ObjectModule, Some(bsl_metadata::MdoType::Catalog));
        let unknown_owner = owner(bsl_metadata::ModuleType::ObjectModule, None);
        let common = owner(bsl_metadata::ModuleType::CommonModule, None);
        let external_processor = owner(
            bsl_metadata::ModuleType::ObjectModule,
            Some(bsl_metadata::MdoType::ExternalDataProcessor),
        );

        for other in [catalog, unknown_owner, common, external_processor] {
            assert!(!is_report_object_module_event_handler("ПриКомпоновкеРезультата", other));
            assert!(!is_report_object_module_event_handler("OnComposeResult", other));
        }
    }

    #[test]
    fn test_settings_storage_manager_module_handlers() {
        let storage_manager = ModuleOwner {
            module_type: bsl_metadata::ModuleType::ManagerModule,
            mdo_type: None,
            is_settings_storage: true,
        };
        for name in [
            "ОбработкаЗагрузки",
            "обработкасохранения",
            "ОБРАБОТКАПОЛУЧЕНИЯОПИСАНИЯ",
            "ОбработкаУстановкиОписания",
        ] {
            assert!(is_settings_storage_manager_module_event_handler(name, storage_manager));
        }
        assert!(!is_settings_storage_manager_module_event_handler("МойМетод", storage_manager));

        let catalog_manager =
            owner(bsl_metadata::ModuleType::ManagerModule, Some(bsl_metadata::MdoType::Catalog));
        let unknown_manager = owner(bsl_metadata::ModuleType::ManagerModule, None);
        let wrong_module_kind = ModuleOwner {
            module_type: bsl_metadata::ModuleType::ObjectModule,
            mdo_type: None,
            is_settings_storage: true,
        };
        for other in [catalog_manager, unknown_manager, wrong_module_kind] {
            assert!(!is_settings_storage_manager_module_event_handler("ОбработкаЗагрузки", other));
        }
    }

    #[test]
    fn test_manager_module_handlers() {
        assert!(is_platform_event_handler("ОбработкаПолученияДанныхВыбора"));
        assert!(is_platform_event_handler("ChoiceDataGetProcessing"));
        assert!(is_platform_event_handler("ОбработкаПолученияФормы"));
        assert!(is_platform_event_handler("FormGetProcessing"));
        assert!(is_platform_event_handler("ОбработкаПолученияПредставления"));
        assert!(is_platform_event_handler("PresentationGetProcessing"));
        assert!(is_platform_event_handler("ОбработкаПолученияПолейПредставления"));
        assert!(is_platform_event_handler("PresentationFieldsGetProcessing"));
    }

    #[test]
    fn test_command_module_handlers() {
        assert!(is_platform_event_handler("ОбработкаКоманды"));
        assert!(is_platform_event_handler("CommandProcessing"));
    }

    #[test]
    fn test_case_insensitive() {
        assert!(is_platform_event_handler("передзаписью"));
        assert!(is_platform_event_handler("ПЕРЕДЗАПИСЬЮ"));
        assert!(is_platform_event_handler("beforewrite"));
        assert!(is_platform_event_handler("BEFOREWRITE"));
    }

    #[test]
    fn test_non_handler() {
        assert!(!is_platform_event_handler("МойМетод"));
        assert!(!is_platform_event_handler("MyMethod"));
        assert!(!is_platform_event_handler(""));
    }
}
