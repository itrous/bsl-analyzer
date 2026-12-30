//! Platform facts the IDE layers ask for by name: deprecation registry entries,
//! security categories, type spellings, global-function availability and the form
//! context property contract. These are projections over `bsl-platform`; the
//! semantics of each fact stay in the platform crate.
//!
//! Values of [`PlatformVersion`] and [`SecurityCategory`] already cross this
//! facade in `hir_ty::infer::InferenceDiagnostic` and `hir::compat_mode`, so those
//! two names are also re-exported at the crate root. Everything else lives under
//! `hir::platform_facts`.

pub use bsl_platform::deprecation::{
    CompatibilityBucket, DeprecationEntry, DisplayKind, ElementKind, LifecycleGroup, Lookup,
};
pub use bsl_platform::security::Category as SecurityCategory;
pub use bsl_platform::PlatformVersion;

use bsl_metadata::{MdoType, ModuleType};
use bsl_platform::{ContextAvailability, PlatformDataInner, PlatformMethod, PlatformType};
use hir_def::ty::MetadataKind;
use hir_def::ModuleMetadata;
use hir_ty::form_self::{FORM_TYPE_NAME, ORDINARY_FORM_TYPE_NAME};
use stdx::case::fold_lower_per_char;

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
pub fn platform_type_english_name(type_name: &str) -> Option<&'static str> {
    let ty = served_type(type_name)?;
    (!ty.english_name.is_empty()).then_some(ty.english_name.as_str())
}

/// `None` when the platform has no global function `name`; `Some(true)` when it is
/// available only to the thick client (neither thin, web nor mobile client sees it).
pub fn global_function_is_thick_client_only(name: &str) -> Option<bool> {
    let function = PlatformDataInner::instance().get_global_function(name)?;
    Some(function.context.is_some_and(|availability| {
        !availability.thin_client && !availability.web_client && !availability.mobile_client
    }))
}

/// Where a method of the module's own platform type is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnTypeMethod {
    /// In the thin, web or mobile client.
    pub on_client: bool,
    pub on_server: bool,
}

/// The method `name` of the platform type a module belongs to: the managed form, the
/// object, the manager, the record set or the value manager. `None` when the module has no
/// such type or the type has no such method.
///
/// The compatibility mode `mode` hides no method of a type, and the catalog dates the members
/// of a renamed type by the renaming, so their versions are not compared with it.
pub fn own_type_method(
    metadata: &ModuleMetadata,
    name: &str,
    mode: Option<PlatformVersion>,
) -> Option<OwnTypeMethod> {
    let type_name = own_platform_type(metadata)?;
    let method = type_method(type_name, name)?;
    // The platform accepts a declaration of this name in mode 8.3.10 and refuses it from
    // 8.3.17 on.
    if type_name == "ChartOfCharacteristicTypesObject"
        && stdx::case::eq_ignore_case(&method.name, "ПолноеНаименование")
        && mode.is_some_and(|mode| REFUSES_FULL_DESCRIPTION.release_newer_than(mode))
    {
        return None;
    }
    let context = ContextAvailability::effective(method.context.as_ref());
    Some(OwnTypeMethod {
        on_client: context.thin_client || context.web_client || context.mobile_client,
        on_server: context.server,
    })
}

const REFUSES_FULL_DESCRIPTION: PlatformVersion =
    PlatformVersion { major: 8, minor: 3, patch: 17, build: None };

fn own_platform_type(metadata: &ModuleMetadata) -> Option<&'static str> {
    let owner = || -> Option<MdoType> {
        let register = || metadata.register.as_ref().map(|register| register.mdo_type());
        metadata.mdo.as_ref().map(|mdo| mdo.mdo_type).or_else(register)
    };
    let kind = match metadata.module_type {
        ModuleType::FormModule => {
            return metadata.form.as_ref()?.is_managed().then_some(FORM_TYPE_NAME);
        }
        ModuleType::ManagerModule => return owner()?.manager_type_prefix(),
        ModuleType::ObjectModule => MetadataKind::object_kind_for(owner()?)?,
        ModuleType::RecordSetModule => MetadataKind::record_set_kind_for(owner()?)?,
        ModuleType::ValueManagerModule => MetadataKind::ConstantValueManager,
        _ => return None,
    };
    kind.platform_prefix().or_else(|| kind.bare_platform_type())
}

/// A method of `type_name`, which the catalog lists either as it is or with the placeholder
/// of the metadata object's name after a dot.
fn type_method(type_name: &str, name: &str) -> Option<&'static PlatformMethod> {
    let data = PlatformDataInner::instance();
    data.get_method(type_name, name).or_else(|| {
        data.get_manager_methods(type_name).into_iter().find(|method| {
            stdx::case::eq_ignore_case(&method.name, name)
                || stdx::case::eq_ignore_case(&method.english_name, name)
        })
    })
}

/// Folded (ru and en) names of the platform properties of the form context:
/// the properties of the selected form type (`managed_form` picks
/// `ФормаКлиентскогоПриложения`, otherwise `Форма`) and of every form extension.
/// Assigning one of these names is a write to the form context, not a dead local.
pub fn form_context_property_names(managed_form: bool) -> Vec<String> {
    let data = PlatformDataInner::instance();
    let form_type_name = if managed_form { FORM_TYPE_NAME } else { ORDINARY_FORM_TYPE_NAME };

    let mut names: Vec<String> = data
        .get_type_properties(form_type_name)
        .into_iter()
        .flat_map(|prop| [fold_lower_per_char(&prop.name), fold_lower_per_char(&prop.english_name)])
        .collect();
    names.extend(data.form_extension_property_names().iter().map(|name| name.to_string()));
    names
}

fn served_type(type_name: &str) -> Option<&'static PlatformType> {
    PlatformDataInner::instance().get_type(type_name)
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
        if built_in_facts_are_served() {
            assert_eq!(platform_type_english_name("HTTPСоединение"), Some("HTTPConnection"));
        }
        assert_eq!(platform_type_english_name("НетТакогоТипаXYZ"), None);
    }

    #[test]
    fn the_client_availability_projection_reads_the_served_context() {
        if built_in_facts_are_served() {
            assert_eq!(global_function_is_thick_client_only("ПолучитьОбщуюФорму"), Some(true));
            assert_eq!(global_function_is_thick_client_only("Цел"), Some(false));
        }
        assert_eq!(global_function_is_thick_client_only("НетТакойФункцииXYZ"), None);
    }

    #[test]
    fn the_form_context_projection_keeps_the_two_form_contracts_apart() {
        let managed = form_context_property_names(true);
        let ordinary = form_context_property_names(false);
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

    fn owned(module_type: ModuleType, mdo_type: MdoType) -> ModuleMetadata {
        ModuleMetadata {
            module_type,
            execution_context: None,
            common_module: None,
            mdo: Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(mdo_type, "Проба"))),
            register: None,
            command: None,
            http_service: None,
            web_service: None,
            integration_service: None,
            form: None,
        }
    }

    #[test]
    fn a_module_knows_the_methods_of_its_own_platform_type() {
        if !built_in_facts_are_served() {
            return;
        }
        for (module_type, mdo_type, own, foreign) in [
            (ModuleType::ObjectModule, MdoType::Catalog, "записать", "СоздатьЭлемент"),
            (ModuleType::ObjectModule, MdoType::Document, "Write", "НайтиПоНомеру"),
            (ModuleType::ObjectModule, MdoType::DataProcessor, "ПолучитьМакет", "Записать"),
            (ModuleType::ObjectModule, MdoType::ExternalDataProcessor, "GetForm", "Записать"),
            (ModuleType::ObjectModule, MdoType::ExternalReport, "СкомпоноватьРезультат", "Создать"),
            (ModuleType::ManagerModule, MdoType::Catalog, "СоздатьЭлемент", "Записать"),
            (ModuleType::ManagerModule, MdoType::InformationRegister, "SliceLast", "Записать"),
            (ModuleType::RecordSetModule, MdoType::InformationRegister, "Прочитать", "Открыть"),
            (ModuleType::ValueManagerModule, MdoType::Constant, "Записать", "Закрыть"),
        ] {
            let metadata = owned(module_type, mdo_type);
            let case = format!("{module_type:?} {mdo_type:?}");
            assert!(own_type_method(&metadata, own, None).is_some(), "{case}: {own}");
            assert_eq!(own_type_method(&metadata, foreign, None), None, "{case}: {foreign}");
        }
        let common = owned(ModuleType::CommonModule, MdoType::CommonModule);
        assert_eq!(own_type_method(&common, "Записать", None), None);
    }

    #[test]
    fn a_compatibility_mode_frees_only_the_measured_name() {
        if !built_in_facts_are_served() {
            return;
        }
        let mode = PlatformVersion::parse_release;
        let mut form = owned(ModuleType::FormModule, MdoType::Catalog);
        form.form = Some(std::sync::Arc::new(bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Managed,
            Default::default(),
        )));
        assert!(own_type_method(&form, "Открыть", mode("8.3.10")).is_some());

        let chart = owned(ModuleType::ObjectModule, MdoType::ChartOfCharacteristicTypes);
        assert!(own_type_method(&chart, "FullDescr", mode("8.3.10")).is_none());
        assert!(own_type_method(&chart, "ПолноеНаименование", mode("8.3.17")).is_some());
        assert!(own_type_method(&chart, "Записать", mode("8.3.10")).is_some());
    }
}
