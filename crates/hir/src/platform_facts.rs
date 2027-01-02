//! Platform facts the IDE layers ask for by name: deprecation registry entries,
//! security categories, type spellings, global-function availability and the form
//! context property contract. These are projections over `bsl-platform`; the
//! semantics of each fact stay in the platform crate.
//!
//! Values of [`PlatformVersion`] and [`SecurityCategory`] already cross this
//! facade in `hir_ty::infer::InferenceDiagnostic` and `hir::compat_mode`, so those
//! two names are also re-exported at the crate root. Everything else lives under
//! `hir::platform_facts`.

pub use bsl_platform::capability::{
    CapabilityEntry, Category as CapabilityCategory, EntryKind as CapabilityEntryKind,
};
pub use bsl_platform::deprecation::{
    CompatibilityBucket, DeprecationEntry, DisplayKind, ElementKind, LifecycleGroup, Lookup,
};
pub use bsl_platform::event_handlers::{
    is_data_write_event_handler, is_external_connection_event_handler,
    is_managed_application_event_handler, is_managed_form_event_handler, is_on_write_event_handler,
    is_ordinary_application_event_handler, is_platform_event_handler,
    is_session_module_event_handler, managed_form_event_context, FormEventContext,
    MANAGED_FORM_EVENT_HANDLERS,
};
pub use bsl_platform::security::Category as SecurityCategory;
pub use bsl_platform::PlatformVersion;
pub use hir_ty::platform_global_lookup::global_function_names;
pub use hir_ty::this_object::conflicts_with_own_type_method;
pub use hir_ty::type_literal::{bare_string_literal, constructed_type_name, type_ctor_literal};

use bsl_platform::PlatformDataInner;
use hir_ty::form_self::{FORM_TYPE_NAME, ORDINARY_FORM_TYPE_NAME};
use stdx::case::{fold_lower_per_char, CaseExt};

/// The capability registry entry matching `(category, kind, name)`, if any.
pub fn capability_entry(
    category: CapabilityCategory,
    kind: CapabilityEntryKind,
    name: &str,
) -> Option<&'static CapabilityEntry> {
    bsl_platform::capability::registry().lookup(category, kind, name)
}

/// Replacement spelling (in the input's language) for a global-method capability
/// entry (e.g. modal or synchronous calls).
pub fn capability_replacement(category: CapabilityCategory, name: &str) -> Option<&'static str> {
    let lower = name.fold_lower();
    let entry = bsl_platform::capability::registry().lookup_lc(
        category,
        CapabilityEntryKind::GlobalMethod,
        &lower,
    )?;
    let replacement = entry.replacement?;
    if lower == entry.ru.fold_lower() {
        return Some(replacement.ru);
    }
    if lower == entry.en.fold_lower() {
        return Some(replacement.en);
    }
    None
}

/// The deprecation registry entry that matches `query`, if any.
pub fn deprecated_entry(query: Lookup<'_>) -> Option<&'static DeprecationEntry> {
    bsl_platform::deprecation::registry().lookup(query)
}

/// Every deprecation registry entry, in declaration order.
pub fn deprecated_entries() -> &'static [DeprecationEntry] {
    bsl_platform::deprecation::registry().entries()
}

/// Security category of the platform global method `name`.
pub fn security_category_of_global(name: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry().lookup_global(name).map(|entry| entry.category)
}

/// Security category of the constructor of platform type `type_name`.
pub fn security_category_of_constructor(type_name: &str) -> Option<SecurityCategory> {
    bsl_platform::security::registry().lookup_constructor(type_name).map(|entry| entry.category)
}

/// The English spelling of platform type `type_name`; `None` when the served
/// snapshot does not know the type or lists no English name for it.
pub fn platform_type_english_name<'a>(
    platform: &'a PlatformDataInner,
    type_name: &str,
) -> Option<&'a str> {
    let ty = platform.get_type(type_name)?;
    (!ty.english_name.is_empty()).then_some(ty.english_name.as_str())
}

/// `None` when the platform has no global function `name`; `Some(true)` when it is
/// available only to the thick client (neither thin, web nor mobile client sees it).
pub fn global_function_is_thick_client_only(
    platform: &PlatformDataInner,
    name: &str,
) -> Option<bool> {
    let function = platform.get_global_function(name)?;
    Some(function.context.is_some_and(|availability| {
        !availability.thin_client && !availability.web_client && !availability.mobile_client
    }))
}

/// Folded (ru and en) names of the platform properties of the form context:
/// the properties of the selected form type (`managed_form` picks
/// `ФормаКлиентскогоПриложения`, otherwise `Форма`) and of every form extension.
/// Assigning one of these names is a write to the form context, not a dead local.
pub fn form_context_property_names(
    platform: &PlatformDataInner,
    managed_form: bool,
) -> Vec<String> {
    let form_type_name = if managed_form { FORM_TYPE_NAME } else { ORDINARY_FORM_TYPE_NAME };

    let mut names: Vec<String> = platform
        .get_type_properties(form_type_name)
        .into_iter()
        .flat_map(|prop| [fold_lower_per_char(&prop.name), fold_lower_per_char(&prop.english_name)])
        .collect();
    names.extend(platform.form_extension_property_names().iter().map(|name| name.to_string()));
    names
}

/// Folded (ru and en) standard platform property names of a specific managed form's own
/// context (`ФормаКлиентскогоПриложения` plus the extension contributed by its main attribute,
/// if known). Used to detect shadowing of form context members without pulling in properties
/// of unrelated form extensions.
pub fn managed_form_standard_property_names(
    platform: &PlatformDataInner,
    form: &bsl_metadata::Form,
) -> Vec<String> {
    hir_ty::form_self::managed_form_platform_type_names(form)
        .flat_map(|type_name| platform.get_type_properties(type_name))
        .flat_map(|prop| [fold_lower_per_char(&prop.name), fold_lower_per_char(&prop.english_name)])
        .filter(|name| !name.is_empty())
        .collect()
}

/// The module the platform is looking at: its kind plus the metadata object that owns it.
/// Both facts together decide which events can be raised here at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventModuleOwner {
    pub module_type: bsl_metadata::ModuleType,
    pub mdo_type: Option<bsl_metadata::MdoType>,
    /// A settings storage has no `MdoType`, so `mdo_type` cannot tell it from an owner that
    /// was not found.
    // shortcut: path-based while SettingsStorage has no MdoType; drop once ModuleMetadata carries it
    pub is_settings_storage: bool,
}

impl EventModuleOwner {
    pub fn from_metadata(
        metadata: &crate::ModuleMetadata,
        file_path: impl FnOnce() -> Option<String>,
    ) -> Self {
        Self {
            module_type: metadata.module_type,
            mdo_type: metadata
                .mdo
                .as_ref()
                .map(|mdo| mdo.mdo_type)
                .or_else(|| metadata.register.as_ref().map(|reg| reg.mdo_type())),
            is_settings_storage: metadata.module_type == bsl_metadata::ModuleType::ManagerModule
                && file_path().is_some_and(|path| {
                    bsl_metadata::module_path::is_settings_storage_manager_module(
                        &path.replace('\\', "/"),
                    )
                }),
        }
    }

    /// The events only this kind of object raises in this kind of module.
    fn own_events(self) -> &'static [&'static [&'static str]] {
        use bsl_metadata::{MdoType, ModuleType};
        use bsl_platform::event_handlers as eh;

        if self.module_type == ModuleType::ManagerModule && self.is_settings_storage {
            return &[eh::SETTINGS_STORAGE_MANAGER_MODULE_HANDLERS];
        }
        let Some(mdo_type) = self.mdo_type else {
            return &[];
        };
        match (self.module_type, mdo_type) {
            (ModuleType::ObjectModule, MdoType::Report | MdoType::ExternalReport) => {
                &[eh::REPORT_OBJECT_MODULE_HANDLERS]
            }
            (ModuleType::ObjectModule, MdoType::Task) => &[
                eh::TASK_OBJECT_MODULE_HANDLERS,
                eh::INTERACTIVE_ACTIVATION_HANDLERS,
                eh::DATA_HISTORY_OBJECT_HANDLERS,
            ],
            (ModuleType::ObjectModule, MdoType::BusinessProcess) => {
                &[eh::INTERACTIVE_ACTIVATION_HANDLERS, eh::DATA_HISTORY_OBJECT_HANDLERS]
            }
            (ModuleType::ObjectModule, MdoType::ExchangePlan) => {
                &[eh::EXCHANGE_PLAN_OBJECT_MODULE_HANDLERS, eh::DATA_HISTORY_OBJECT_HANDLERS]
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
                &[eh::DATA_HISTORY_OBJECT_HANDLERS]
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
            ) => &[eh::DATA_HISTORY_MANAGER_HANDLERS],
            _ => &[],
        }
    }

    pub fn is_report_object_module(self) -> bool {
        self.module_type == bsl_metadata::ModuleType::ObjectModule
            && matches!(
                self.mdo_type,
                Some(bsl_metadata::MdoType::Report | bsl_metadata::MdoType::ExternalReport)
            )
    }
}

/// An event raised only for specific kinds of metadata objects (reports, settings storages,
/// task execution, data exchange, data history).
pub fn is_event_handler_of_owner(name: &str, owner: EventModuleOwner) -> bool {
    let events = owner.own_events();
    if events.is_empty() {
        return false;
    }

    let lower = name.fold_lower();
    events.iter().any(|names| names.contains(&lower.as_str()))
}

/// Whether `name` is a platform-invoked event handler for the specific module kind and
/// metadata owner described by `owner`.
///
/// Only `ModuleType::Unknown` falls back to the cross-module union
/// [`is_platform_event_handler`]; known module types check only events the platform actually
/// raises on that module kind and (when known) that metadata object kind.
pub fn is_module_event_handler(name: &str, owner: EventModuleOwner) -> bool {
    use bsl_metadata::{MdoType, ModuleType};
    use bsl_platform::event_handlers as eh;

    match owner.module_type {
        ModuleType::ObjectModule => {
            if is_event_handler_of_owner(name, owner) {
                return true;
            }
            let Some(mdo_type) = owner.mdo_type else {
                return eh::is_object_module_event_handler(name);
            };
            let lower = name.fold_lower();
            let key = lower.as_str();
            match mdo_type {
                MdoType::Document => {
                    eh::PERSISTENT_OBJECT_COMMON_HANDLERS.contains(&key)
                        || eh::NUMBERED_OBJECT_HANDLERS.contains(&key)
                        || eh::DOCUMENT_POSTING_HANDLERS.contains(&key)
                }
                MdoType::Catalog
                | MdoType::ChartOfCharacteristicTypes
                | MdoType::ChartOfAccounts
                | MdoType::ChartOfCalculationTypes
                | MdoType::ExchangePlan => {
                    eh::PERSISTENT_OBJECT_COMMON_HANDLERS.contains(&key)
                        || eh::CODED_OBJECT_HANDLERS.contains(&key)
                }
                MdoType::BusinessProcess | MdoType::Task => {
                    eh::PERSISTENT_OBJECT_COMMON_HANDLERS.contains(&key)
                        || eh::NUMBERED_OBJECT_HANDLERS.contains(&key)
                }
                MdoType::Report
                | MdoType::ExternalReport
                | MdoType::DataProcessor
                | MdoType::ExternalDataProcessor => {
                    eh::PROCESSING_OBJECT_COMMON_HANDLERS.contains(&key)
                }
                _ => false,
            }
        }
        ModuleType::ManagerModule => {
            eh::is_manager_module_event_handler(name) || is_event_handler_of_owner(name, owner)
        }
        ModuleType::RecordSetModule | ModuleType::ValueManagerModule => {
            eh::is_record_or_value_manager_event_handler(name)
                || is_event_handler_of_owner(name, owner)
        }
        ModuleType::CommandModule => eh::is_command_module_event_handler(name),
        ModuleType::ManagedApplicationModule
        | ModuleType::OrdinaryApplicationModule
        | ModuleType::ApplicationModule
        | ModuleType::ExternalConnectionModule
        | ModuleType::SessionModule => {
            is_application_or_session_event_handler(name, owner.module_type)
        }
        ModuleType::Unknown => {
            is_platform_event_handler(name) || is_event_handler_of_owner(name, owner)
        }
        _ => false,
    }
}

/// Application- and session-module lifecycle hooks that the platform invokes in
/// `module_type` (returns `false` for all other module kinds).
pub fn is_application_or_session_event_handler(
    name: &str,
    module_type: bsl_metadata::ModuleType,
) -> bool {
    use bsl_metadata::ModuleType;

    match module_type {
        ModuleType::ManagedApplicationModule => is_managed_application_event_handler(name),
        // The generic `ApplicationModule` is the pre-split single application module;
        // treat it as the ordinary application module (lifecycle + external event),
        // never the managed-only UI handlers.
        ModuleType::OrdinaryApplicationModule | ModuleType::ApplicationModule => {
            is_ordinary_application_event_handler(name)
        }
        ModuleType::ExternalConnectionModule => is_external_connection_event_handler(name),
        ModuleType::SessionModule => is_session_module_event_handler(name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deprecation_projection_serves_the_compiled_registry() {
        let entry = deprecated_entry(Lookup::global_method("ТекущаяДата"))
            .expect("ТекущаяДата is a compiled deprecation entry");
        assert_eq!(entry.ru, "ТекущаяДата");
        assert_eq!(entry.group, LifecycleGroup::DateTime);
        assert!(deprecated_entry(Lookup::global_method("НетТакойФункцииXYZ")).is_none());
        let registry = bsl_platform::deprecation::registry();
        let registered_entry = registry.lookup(Lookup::global_method("ТекущаяДата")).unwrap();
        assert!(std::ptr::eq(entry, registered_entry));
        assert!(std::ptr::eq(deprecated_entries(), registry.entries()));
    }

    #[test]
    fn the_capability_projection_serves_membership_and_replacements() {
        assert!(capability_entry(
            CapabilityCategory::TemporaryFilesDirectory,
            CapabilityEntryKind::GlobalMethod,
            "КаталогВременныхФайлов",
        )
        .is_some());
        assert!(capability_entry(
            CapabilityCategory::AsyncCall,
            CapabilityEntryKind::GlobalMethod,
            "ПоказатьВводЧисла",
        )
        .is_some());
        assert_eq!(
            capability_replacement(CapabilityCategory::ModalWindow, "ОткрытьФормуМодально"),
            Some("ОткрытьФорму"),
        );
        assert_eq!(
            capability_replacement(CapabilityCategory::SynchronousCall, "DoQueryBox"),
            Some("ShowQueryBox"),
        );
        assert_eq!(
            capability_replacement(CapabilityCategory::ModalWindow, "НетТакойФункцииXYZ"),
            None
        );
    }

    #[test]
    fn the_security_projection_reports_the_entry_category() {
        assert_eq!(
            security_category_of_global("Вычислить"),
            Some(SecurityCategory::ExecuteExternalCode)
        );
        assert_eq!(security_category_of_global("НетТакойФункцииXYZ"), None);
        assert_eq!(
            security_category_of_constructor("HTTPСоединение"),
            Some(SecurityCategory::Internet)
        );
        assert_eq!(security_category_of_constructor("НетТакогоТипаXYZ"), None);
    }

    /// The profile the diagnostic cross-tests run under.
    fn built_in_facts_are_served() -> bool {
        !cfg!(corpus_contract) && std::env::var_os(bsl_platform::CORPUS_ENV).is_none()
    }

    #[test]
    fn the_english_name_projection_follows_the_served_type() {
        let platform = PlatformDataInner::instance();
        if built_in_facts_are_served() {
            assert_eq!(
                platform_type_english_name(platform, "HTTPСоединение"),
                Some("HTTPConnection")
            );
        }
        assert_eq!(platform_type_english_name(platform, "НетТакогоТипаXYZ"), None);
    }

    #[test]
    fn the_client_availability_projection_reads_the_served_context() {
        let platform = PlatformDataInner::instance();
        if built_in_facts_are_served() {
            assert_eq!(
                global_function_is_thick_client_only(platform, "ПолучитьОбщуюФорму"),
                Some(true)
            );
            assert_eq!(global_function_is_thick_client_only(platform, "Цел"), Some(false));
        }
        assert_eq!(global_function_is_thick_client_only(platform, "НетТакойФункцииXYZ"), None);
    }

    #[test]
    fn the_form_context_projection_keeps_the_two_form_contracts_apart() {
        let platform = PlatformDataInner::instance();
        let managed = form_context_property_names(platform, true);
        let ordinary = form_context_property_names(platform, false);
        if built_in_facts_are_served() {
            assert!(managed.iter().any(|name| name == "ключназначенияиспользования"));
            assert!(managed.iter().any(|name| name == "purposeusekey"));
            assert!(managed.iter().any(|name| name == "вариантмодифицирован"));
            assert!(!managed.iter().any(|name| name == "разрешитьзакрытие"));

            assert!(ordinary.iter().any(|name| name == "разрешитьзакрытие"));
            assert!(ordinary.iter().any(|name| name == "allowclose"));
            assert!(ordinary.iter().any(|name| name == "вариантмодифицирован"));
            assert!(!ordinary.iter().any(|name| name == "ключназначенияиспользования"));
        }
        // Folded names are the contract on any snapshot.
        for name in managed.iter().chain(&ordinary) {
            assert_eq!(name, &fold_lower_per_char(name));
        }
    }

    fn owner(
        module_type: bsl_metadata::ModuleType,
        mdo_type: Option<bsl_metadata::MdoType>,
    ) -> EventModuleOwner {
        EventModuleOwner { module_type, mdo_type, is_settings_storage: false }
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
        let cases: [(&str, &str, &[EventModuleOwner]); 6] = [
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
    fn report_and_settings_storage_handlers_are_scoped_to_their_owners() {
        use bsl_metadata::{MdoType, ModuleType};

        for report in [
            owner(ModuleType::ObjectModule, Some(MdoType::Report)),
            owner(ModuleType::ObjectModule, Some(MdoType::ExternalReport)),
        ] {
            assert!(is_event_handler_of_owner("ПриКомпоновкеРезультата", report));
            assert!(is_event_handler_of_owner("OnComposeResult", report));
            assert!(is_event_handler_of_owner("прикомпоновкерезультата", report));
            assert!(!is_event_handler_of_owner("МойМетод", report));
        }
        for other in [
            owner(ModuleType::ObjectModule, Some(MdoType::Catalog)),
            owner(ModuleType::ObjectModule, None),
            owner(ModuleType::CommonModule, None),
            owner(ModuleType::ObjectModule, Some(MdoType::ExternalDataProcessor)),
        ] {
            assert!(!is_event_handler_of_owner("ПриКомпоновкеРезультата", other));
            assert!(!is_event_handler_of_owner("OnComposeResult", other));
        }

        let storage_manager = EventModuleOwner {
            module_type: ModuleType::ManagerModule,
            mdo_type: None,
            is_settings_storage: true,
        };
        for name in [
            "ОбработкаЗагрузки",
            "обработкасохранения",
            "ОБРАБОТКАПОЛУЧЕНИЯОПИСАНИЯ",
            "ОбработкаУстановкиОписания",
        ] {
            assert!(is_event_handler_of_owner(name, storage_manager));
        }
        assert!(!is_event_handler_of_owner("МойМетод", storage_manager));
        for other in [
            owner(ModuleType::ManagerModule, Some(MdoType::Catalog)),
            owner(ModuleType::ManagerModule, None),
            EventModuleOwner {
                module_type: ModuleType::ObjectModule,
                mdo_type: None,
                is_settings_storage: true,
            },
        ] {
            assert!(!is_event_handler_of_owner("ОбработкаЗагрузки", other));
        }
    }

    #[test]
    fn application_and_session_hooks_are_scoped_to_their_module_types() {
        use bsl_metadata::ModuleType;

        assert!(is_application_or_session_event_handler(
            "ПриНачалеРаботыСистемы",
            ModuleType::ExternalConnectionModule
        ));
        assert!(!is_application_or_session_event_handler(
            "ПередНачаломРаботыСистемы",
            ModuleType::ExternalConnectionModule
        ));
        assert!(is_application_or_session_event_handler(
            "ПередНачаломРаботыСистемы",
            ModuleType::OrdinaryApplicationModule
        ));
        assert!(is_application_or_session_event_handler(
            "ПередНачаломРаботыСистемы",
            ModuleType::ApplicationModule
        ));
        assert!(!is_application_or_session_event_handler(
            "ПриГлобальномПоиске",
            ModuleType::OrdinaryApplicationModule
        ));
        assert!(!is_application_or_session_event_handler(
            "ПриГлобальномПоиске",
            ModuleType::ApplicationModule
        ));
        assert!(is_application_or_session_event_handler(
            "ПриГлобальномПоиске",
            ModuleType::ManagedApplicationModule
        ));
        assert!(is_application_or_session_event_handler(
            "УстановкаПараметровСеанса",
            ModuleType::SessionModule
        ));
        assert!(!is_application_or_session_event_handler(
            "УстановкаПараметровСеанса",
            ModuleType::CommonModule
        ));
        assert!(!is_application_or_session_event_handler(
            "ОбработкаПроведения",
            ModuleType::CommonModule
        ));
    }

    #[test]
    fn from_metadata_skips_file_path_lookup_outside_manager_modules() {
        let mut metadata = crate::ModuleMetadata::unknown(bsl_metadata::ModuleType::CommonModule);
        let owner = EventModuleOwner::from_metadata(&metadata, || {
            panic!("non-manager module must not query file_path")
        });
        assert!(!owner.is_settings_storage);

        metadata.module_type = bsl_metadata::ModuleType::ManagerModule;
        let owner = EventModuleOwner::from_metadata(&metadata, || {
            Some("SettingsStorages/Хранилище/Ext/ManagerModule.bsl".to_string())
        });
        assert!(owner.is_settings_storage);
    }
}
