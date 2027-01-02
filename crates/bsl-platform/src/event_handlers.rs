//! Single source of truth for 1C:Enterprise platform event handler names and
//! managed-form `Form.xml` event contexts.
//!
//! These are pure platform facts (independent of configuration metadata). Module-kind
//! and metadata-object ownership mapping lives in `hir::platform_facts`.

use stdx::case::CaseExt;

/// `ПриЗаписи` / `OnWrite` object-module event handler spellings, case-folded.
const ON_WRITE_EVENT_HANDLERS: &[&str] = &["призаписи", "onwrite"];

/// `ПередЗаписью` / `ПередУдалением` spellings that complete the `ОбменДанными.Загрузка`
/// data-write set alongside [`ON_WRITE_EVENT_HANDLERS`], case-folded.
const BEFORE_WRITE_AND_DELETE_EVENT_HANDLERS: &[&str] =
    &["передзаписью", "beforewrite", "передудалением", "beforedelete"];

/// Common lifecycle events shared by persistent reference objects (`Catalog`, `Document`,
/// `ChartOfCharacteristicTypes`, `ChartOfAccounts`, `ChartOfCalculationTypes`,
/// `BusinessProcess`, `Task`, `ExchangePlan`), case-folded.
pub const PERSISTENT_OBJECT_COMMON_HANDLERS: &[&str] = &[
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
];

/// Code-assignment event of coded objects (`Catalog`, `ChartOfCharacteristicTypes`,
/// `ChartOfAccounts`, `ChartOfCalculationTypes`, `ExchangePlan`), case-folded.
pub const CODED_OBJECT_HANDLERS: &[&str] = &["приустановкеновогокода", "onsetnewcode"];

/// Number-assignment event of numbered objects (`Document`, `BusinessProcess`, `Task`),
/// case-folded.
pub const NUMBERED_OBJECT_HANDLERS: &[&str] = &["приустановкеновогономера", "onsetnewnumber"];

/// Document-only posting events, case-folded.
pub const DOCUMENT_POSTING_HANDLERS: &[&str] =
    &["обработкапроведения", "posting", "обработкаудаленияпроведения", "undoposting"];

/// Non-persistent object-module events (`DataProcessor`, `ExternalDataProcessor`, `Report`,
/// `ExternalReport`), case-folded.
pub const PROCESSING_OBJECT_COMMON_HANDLERS: &[&str] = &[
    "присозданииобъекта",
    "onobjectcreate",
    "обработказаполнения",
    "filling",
    "обработкапроверкизаполнения",
    "fillcheckprocessing",
];

/// Record-set and constant value-manager event handlers, case-folded.
const RECORD_OR_VALUE_MANAGER_EVENT_HANDLERS: &[&str] = &[
    "передзаписью",
    "beforewrite",
    "призаписи",
    "onwrite",
    "обработкапроверкизаполнения",
    "fillcheckprocessing",
];

/// Manager-module general event handlers (in 1C:Enterprise, `ОбработкаПолученияПредставления`
/// and `ОбработкаПолученияПолейПредставления` belong to the manager module, not the object
/// module), case-folded.
const MANAGER_MODULE_EVENT_HANDLERS: &[&str] = &[
    "обработкаполученияданныхвыбора",
    "choicedatagetprocessing",
    "обработкаполученияформы",
    "formgetprocessing",
    "обработкаполученияпредставления",
    "presentationgetprocessing",
    "обработкаполученияполейпредставления",
    "presentationfieldsgetprocessing",
];

/// Command-module event handlers, case-folded.
const COMMAND_MODULE_EVENT_HANDLERS: &[&str] = &["обработкакоманды", "commandprocessing"];

// Application-family event handlers the platform invokes with no local call site.
// Each set is gated to the module kind that actually exposes it: a name absent here
// is at most a residual false positive, while a name exempted in a module that does
// NOT invoke it would mask a real unused method.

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

/// Event handlers the platform invokes in the session module.
const SESSION_MODULE_EVENT_HANDLERS: &[&str] =
    &["установкапараметровсеанса", "sessionparameterssetting"];

/// Result composition — exposed only by the object module of a report, ordinary or
/// external (ERF).
pub const REPORT_OBJECT_MODULE_HANDLERS: &[&str] = &["прикомпоновкерезультата", "oncomposeresult"];

/// Load, save and description events — exposed only by the manager module of a settings
/// storage. Russian-only: English spellings are not asserted here.
pub const SETTINGS_STORAGE_MANAGER_MODULE_HANDLERS: &[&str] = &[
    "обработказагрузки",
    "обработкасохранения",
    "обработкаполученияописания",
    "обработкаустановкиописания",
];

/// Execution events — exposed only by the object module of a task.
pub const TASK_OBJECT_MODULE_HANDLERS: &[&str] = &[
    "передвыполнением",
    "beforeexecute",
    "перединтерактивнымвыполнением",
    "beforeexecuteinteractively",
    "привыполнении",
    "onexecute",
    "обработкапроверкивыполнения",
    "oncheckexecutionprocessing",
];

/// Interactive activation — exposed by the object modules of a task and a business process.
pub const INTERACTIVE_ACTIVATION_HANDLERS: &[&str] =
    &["обработкаинтерактивнойактивации", "interactiveactivationprocessing"];

/// Data exchange events — exposed only by the object module of an exchange plan.
/// English aliases for the two 8.3.22 `ПередНачаломОтправкиДанных*` handlers are omitted
/// until verified against HBK rather than risk minting a wrong alias.
pub const EXCHANGE_PLAN_OBJECT_MODULE_HANDLERS: &[&str] = &[
    "передначаломотправкиданныхглавному",
    "передначаломотправкиданныхподчиненному",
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

/// Restoring an object from a data history version — exposed by the modules of the data itself.
pub const DATA_HISTORY_OBJECT_HANDLERS: &[&str] =
    &["обработкаформированияповерсииисторииданных", "generatefromdatahistoryversionprocessing"];

/// Reaction to written data history versions — exposed by the manager modules of the same kinds.
pub const DATA_HISTORY_MANAGER_HANDLERS: &[&str] =
    &["обработкапослезаписиверсийисторииданных", "afterwritedatahistoryversionsprocessing"];

/// Events of an ordinary form and of its object/saved-values extension, as
/// `(event, default handler)` pairs: the configurator names a new handler after its
/// event, in the configuration's script language.
pub const ORDINARY_FORM_DEFAULT_HANDLERS: &[(&str, &str)] = &[
    ("ПередОткрытием", "ПередОткрытием"),
    ("BeforeOpen", "BeforeOpen"),
    ("ПриОткрытии", "ПриОткрытии"),
    ("OnOpen", "OnOpen"),
    ("ПриПовторномОткрытии", "ПриПовторномОткрытии"),
    ("OnReopen", "OnReopen"),
    ("ПередЗакрытием", "ПередЗакрытием"),
    ("BeforeClose", "BeforeClose"),
    ("ПриЗакрытии", "ПриЗакрытии"),
    ("OnClose", "OnClose"),
    ("ОбработкаВыбора", "ОбработкаВыбора"),
    ("ChoiceProcessing", "ChoiceProcessing"),
    ("ОбработкаОповещения", "ОбработкаОповещения"),
    ("NotificationProcessing", "NotificationProcessing"),
    ("ОбработкаЗаписиНовогоОбъекта", "ОбработкаЗаписиНовогоОбъекта"),
    ("NewObjectWriteProcessing", "NewObjectWriteProcessing"),
    ("ОбновлениеОтображения", "ОбновлениеОтображения"),
    ("RefreshDisplay", "RefreshDisplay"),
    ("ВнешнееСобытие", "ВнешнееСобытие"),
    ("ExternalEvent", "ExternalEvent"),
    // The form extension: object forms bind the write events and the data change,
    // report and data processor forms the saved-values pair.
    ("ПередЗаписью", "ПередЗаписью"),
    ("BeforeWrite", "BeforeWrite"),
    ("ПриЗаписи", "ПриЗаписи"),
    ("OnWrite", "OnWrite"),
    ("ПослеЗаписи", "ПослеЗаписи"),
    ("AfterWrite", "AfterWrite"),
    ("ПриИзмененииДанных", "ПриИзмененииДанных"),
    ("OnDataChange", "OnDataChange"),
    ("ПередСохранениемЗначений", "ПередСохранениемЗначений"),
    ("BeforeSaveValues", "BeforeSaveValues"),
    ("ПослеВосстановленияЗначений", "ПослеВосстановленияЗначений"),
    ("AfterRestoreValues", "AfterRestoreValues"),
];

/// Canonical (Russian) names of managed form-level event handlers, case-folded.
pub const MANAGED_FORM_EVENT_HANDLERS: &[&str] = &[
    "присозданиинасервере",
    "причтениинасервере",
    "передзаписью",
    "передзаписьюнасервере",
    "призаписинасервере",
    "послезаписинасервере",
    "послезаписи",
    "приоткрытии",
    "передзакрытием",
    "призакрытии",
    "обработкаоповещения",
    "обработкавыбора",
    "обработказаписинового",
    "обработкапроверкизаполнениянасервере",
    "приповторномоткрытии",
    "призагрузкеданныхизнастроекнасервере",
    "присохраненииданныхвнастройкахнасервере",
    "передзагрузкойданныхизнастроекнасервере",
    "обновлениеотображенияданных",
    "выборзначения",
];

/// Compilation context required for a managed form `Form.xml` event handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormEventContext {
    Server,
    Client,
    ServerNoContext,
}

/// Managed form event name (as written in `Form.xml`) -> compilation context its handler
/// must be compiled for (verified on live platform 8.3.27.2214).
const MANAGED_FORM_XML_EVENT_CONTEXTS: &[(&str, FormEventContext)] = &[
    ("AdditionalDetailProcessing", FormEventContext::Client),
    ("AfterDeleteRow", FormEventContext::Client),
    ("AfterWrite", FormEventContext::Client),
    ("AfterWriteAtServer", FormEventContext::Server),
    ("AutoComplete", FormEventContext::Client),
    ("BeforeAddRow", FormEventContext::Client),
    ("BeforeClose", FormEventContext::Client),
    ("BeforeCollapse", FormEventContext::Client),
    ("BeforeCreate", FormEventContext::Client),
    ("BeforeDelete", FormEventContext::Client),
    ("BeforeDeleteRow", FormEventContext::Client),
    ("BeforeEditEnd", FormEventContext::Client),
    ("BeforeExpand", FormEventContext::Client),
    ("BeforeLoadDataFromSettingsAtServer", FormEventContext::Server),
    ("BeforeLoadUserSettingsAtServer", FormEventContext::Server),
    ("BeforeLoadVariantAtServer", FormEventContext::Server),
    ("BeforeRowChange", FormEventContext::Client),
    ("BeforeStartEdit", FormEventContext::Client),
    ("BeforeStartQuickEdit", FormEventContext::Client),
    ("BeforeWrite", FormEventContext::Client),
    ("BeforeWriteAtServer", FormEventContext::Server),
    ("ChoiceProcessing", FormEventContext::Client),
    ("Clearing", FormEventContext::Client),
    ("Click", FormEventContext::Client),
    ("Creating", FormEventContext::Client),
    ("DetailProcessing", FormEventContext::Client),
    ("DocumentComplete", FormEventContext::Client),
    ("Drag", FormEventContext::Client),
    ("DragCheck", FormEventContext::Client),
    ("DragEnd", FormEventContext::Client),
    ("DragStart", FormEventContext::Client),
    ("EditTextChange", FormEventContext::Client),
    ("ExternalEvent", FormEventContext::Client),
    ("FillCheckProcessingAtServer", FormEventContext::Server),
    ("NavigationProcessing", FormEventContext::Client),
    ("NewWriteProcessing", FormEventContext::Client),
    ("NotificationProcessing", FormEventContext::Client),
    ("OnActivate", FormEventContext::Client),
    ("OnActivateCell", FormEventContext::Client),
    ("OnActivateDate", FormEventContext::Client),
    ("OnActivateField", FormEventContext::Client),
    ("OnActivateRow", FormEventContext::Client),
    ("OnChange", FormEventContext::Client),
    ("OnChangeAreaContent", FormEventContext::Client),
    ("OnChangeDisplaySettings", FormEventContext::Client),
    ("OnClick", FormEventContext::Client),
    ("OnClose", FormEventContext::Client),
    ("OnCreateAtServer", FormEventContext::Server),
    ("OnCurrentPageChange", FormEventContext::Client),
    ("OnCurrentRepresentationPeriodChange", FormEventContext::Client),
    ("OnEditEnd", FormEventContext::Client),
    ("OnGetDataAtServer", FormEventContext::ServerNoContext),
    ("OnLoadDataFromSettingsAtServer", FormEventContext::Server),
    ("OnLoadUserSettingsAtServer", FormEventContext::Server),
    ("OnLoadVariantAtServer", FormEventContext::Server),
    ("OnOpen", FormEventContext::Client),
    ("OnPeriodOutput", FormEventContext::Client),
    ("OnReadAtServer", FormEventContext::Server),
    ("OnReopen", FormEventContext::Client),
    ("OnSaveDataInSettingsAtServer", FormEventContext::Server),
    ("OnSaveUserSettingsAtServer", FormEventContext::Server),
    ("OnSaveVariantAtServer", FormEventContext::Server),
    ("OnStartEdit", FormEventContext::Client),
    ("OnUpdateUserSettingSetAtServer", FormEventContext::Server),
    ("OnWriteAtServer", FormEventContext::Server),
    ("Opening", FormEventContext::Client),
    ("RefreshRequestProcessing", FormEventContext::Client),
    ("Selection", FormEventContext::Client),
    ("StartChoice", FormEventContext::Client),
    ("StartListChoice", FormEventContext::Client),
    ("TextEditEnd", FormEventContext::Client),
    ("Tuning", FormEventContext::Client),
    ("URLProcessing", FormEventContext::Client),
    ("ValueChoice", FormEventContext::Client),
];

pub fn is_object_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    let key = lower.as_str();
    PERSISTENT_OBJECT_COMMON_HANDLERS.contains(&key)
        || CODED_OBJECT_HANDLERS.contains(&key)
        || NUMBERED_OBJECT_HANDLERS.contains(&key)
        || DOCUMENT_POSTING_HANDLERS.contains(&key)
        || PROCESSING_OBJECT_COMMON_HANDLERS.contains(&key)
}

pub fn is_record_or_value_manager_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    RECORD_OR_VALUE_MANAGER_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_manager_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    MANAGER_MODULE_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_command_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    COMMAND_MODULE_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_platform_event_handler(name: &str) -> bool {
    is_object_module_event_handler(name)
        || is_manager_module_event_handler(name)
        || is_command_module_event_handler(name)
}

pub fn is_data_write_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    is_data_write_event_handler_folded(&lower)
}

fn is_data_write_event_handler_folded(lower: &str) -> bool {
    ON_WRITE_EVENT_HANDLERS.contains(&lower)
        || BEFORE_WRITE_AND_DELETE_EVENT_HANDLERS.contains(&lower)
}

pub fn is_on_write_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    ON_WRITE_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_managed_application_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    is_ordinary_application_event_handler(&lower)
        || MANAGED_APP_UI_HANDLERS.contains(&lower.as_str())
}

pub fn is_ordinary_application_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    APP_RUN_LIFECYCLE_HANDLERS.contains(&lower.as_str())
        || APP_INTERACTIVE_LIFECYCLE_HANDLERS.contains(&lower.as_str())
        || APP_EXTERNAL_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_external_connection_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    APP_RUN_LIFECYCLE_HANDLERS.contains(&lower.as_str())
}

pub fn is_session_module_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    SESSION_MODULE_EVENT_HANDLERS.contains(&lower.as_str())
}

pub fn is_managed_form_event_handler(name: &str) -> bool {
    let lower = name.fold_lower();
    MANAGED_FORM_EVENT_HANDLERS.contains(&lower.as_str())
}

/// Returns the canonical `Form.xml` event name and required compilation context for a
/// managed form event, if verified.
pub fn managed_form_event_context(event_type: &str) -> Option<(&'static str, FormEventContext)> {
    MANAGED_FORM_XML_EVENT_CONTEXTS.iter().find(|(name, _)| *name == event_type).copied()
}

/// Generic single-word `Form.xml` control-event keys that collide with ordinary UI/layout
/// nouns and are therefore excluded from `all_module_event_handler_names`.
const GENERIC_FORM_XML_CONTROL_KEYS: &[&str] =
    &["Clearing", "Click", "Creating", "Drag", "Opening", "Selection", "Tuning"];

/// Every platform-invoked module event handler name (general object/manager/command,
/// application/session, owner-specific, managed-form Russian names and compound English
/// `Form.xml` event names, and ordinary-form bilingual defaults). Excludes generic
/// single-word `Form.xml` control keys (`Clearing`, `Click`, `Creating`, `Drag`, `Opening`,
/// `Selection`, `Tuning`) so consumers do not conflate common UI nouns with module handlers.
pub fn all_module_event_handler_names() -> impl Iterator<Item = &'static str> {
    let slices: &[&[&str]] = &[
        PERSISTENT_OBJECT_COMMON_HANDLERS,
        CODED_OBJECT_HANDLERS,
        NUMBERED_OBJECT_HANDLERS,
        DOCUMENT_POSTING_HANDLERS,
        PROCESSING_OBJECT_COMMON_HANDLERS,
        MANAGER_MODULE_EVENT_HANDLERS,
        COMMAND_MODULE_EVENT_HANDLERS,
        APP_RUN_LIFECYCLE_HANDLERS,
        APP_INTERACTIVE_LIFECYCLE_HANDLERS,
        APP_EXTERNAL_EVENT_HANDLERS,
        MANAGED_APP_UI_HANDLERS,
        SESSION_MODULE_EVENT_HANDLERS,
        REPORT_OBJECT_MODULE_HANDLERS,
        SETTINGS_STORAGE_MANAGER_MODULE_HANDLERS,
        TASK_OBJECT_MODULE_HANDLERS,
        INTERACTIVE_ACTIVATION_HANDLERS,
        EXCHANGE_PLAN_OBJECT_MODULE_HANDLERS,
        DATA_HISTORY_OBJECT_HANDLERS,
        DATA_HISTORY_MANAGER_HANDLERS,
        MANAGED_FORM_EVENT_HANDLERS,
    ];
    slices
        .iter()
        .flat_map(|slice| slice.iter().copied())
        .chain(ORDINARY_FORM_DEFAULT_HANDLERS.iter().map(|&(event, _)| event))
        .chain(
            MANAGED_FORM_XML_EVENT_CONTEXTS
                .iter()
                .map(|&(event, _)| event)
                .filter(|event| !GENERIC_FORM_XML_CONTROL_KEYS.contains(event)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_manager_and_command_handlers_are_case_insensitive_and_bilingual() {
        for name in [
            "ПередЗаписью",
            "BeforeWrite",
            "передзаписью",
            "ПЕРЕДЗАПИСЬЮ",
            "beforewrite",
            "BEFOREWRITE",
            "ПриЗаписи",
            "OnWrite",
            "ПередУдалением",
            "BeforeDelete",
            "ПриКопировании",
            "OnCopy",
            "ОбработкаЗаполнения",
            "Filling",
            "ОбработкаПроверкиЗаполнения",
            "FillCheckProcessing",
            "ПриСозданииОбъекта",
            "OnObjectCreate",
            "ПриУстановкеНовогоНомера",
            "OnSetNewNumber",
            "ПриУстановкеНовогоКода",
            "OnSetNewCode",
            "ОбработкаПроведения",
            "Posting",
            "ОбработкаУдаленияПроведения",
            "UndoPosting",
            "ОбработкаПолученияДанныхВыбора",
            "ChoiceDataGetProcessing",
            "ОбработкаПолученияФормы",
            "FormGetProcessing",
            "ОбработкаПолученияПредставления",
            "PresentationGetProcessing",
            "ОбработкаПолученияПолейПредставления",
            "PresentationFieldsGetProcessing",
            "ОбработкаКоманды",
            "CommandProcessing",
        ] {
            assert!(is_platform_event_handler(name), "{name}");
        }
        assert!(!is_platform_event_handler("МойМетод"));
        assert!(!is_platform_event_handler("MyMethod"));
        assert!(!is_platform_event_handler(""));
        assert!(!is_platform_event_handler("ПриКомпоновкеРезультата"));
        assert!(!is_platform_event_handler("OnComposeResult"));
    }

    #[test]
    fn data_write_and_on_write_subsets_match_exact_handlers() {
        for name in [
            "ПередЗаписью",
            "BeforeWrite",
            "ПриЗаписи",
            "OnWrite",
            "ПередУдалением",
            "BeforeDelete",
        ] {
            assert!(is_data_write_event_handler(name), "{name}");
        }
        assert!(!is_data_write_event_handler("ОбработкаПроведения"));
        assert!(is_on_write_event_handler("ПриЗаписи"));
        assert!(is_on_write_event_handler("OnWrite"));
        assert!(!is_on_write_event_handler("ПередЗаписью"));
    }

    #[test]
    fn managed_form_handlers_and_xml_contexts() {
        assert!(is_managed_form_event_handler("ПриСозданииНаСервере"));
        assert!(is_managed_form_event_handler("приоткрытии"));
        assert!(!is_managed_form_event_handler("МойМетод"));

        assert_eq!(
            managed_form_event_context("OnCreateAtServer"),
            Some(("OnCreateAtServer", FormEventContext::Server))
        );
        assert_eq!(
            managed_form_event_context("BeforeWrite"),
            Some(("BeforeWrite", FormEventContext::Client))
        );
        assert_eq!(
            managed_form_event_context("OnGetDataAtServer"),
            Some(("OnGetDataAtServer", FormEventContext::ServerNoContext))
        );
        assert_eq!(managed_form_event_context("UnknownEvent"), None);
    }
}
