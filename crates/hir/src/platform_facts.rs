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

use bsl_platform::{PlatformDataInner, PlatformType};
use hir_def::compilation_context::FileCompilationContext;
use hir_def::execution_env::{EnvFlags, EnvOptions};
use hir_def::{MethodDecl, ModuleMetadata};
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

/// Execution environments in which the module's own platform type defines `name`.
pub fn own_type_method_env(
    metadata: &ModuleMetadata,
    name: &str,
    compatibility_mode: Option<PlatformVersion>,
    target_platform_version: Option<&str>,
) -> Option<EnvFlags> {
    hir_ty::this_object::own_type_method_env(
        metadata,
        name,
        compatibility_mode,
        target_platform_version,
    )
}

/// Whether declaring `name` with `decl` in `metadata` conflicts with a method of the
/// module's own platform type in any environment where `decl` compiles with that context.
pub fn conflicts_with_own_type_method(
    metadata: &ModuleMetadata,
    name: &str,
    decl: &MethodDecl,
    compilation_context: Option<&FileCompilationContext>,
    env_options: &EnvOptions,
    compatibility_mode: Option<PlatformVersion>,
    target_platform_version: Option<&str>,
) -> bool {
    hir_ty::this_object::conflicts_with_own_type_method(
        metadata,
        name,
        decl,
        compilation_context,
        env_options,
        compatibility_mode,
        target_platform_version,
    )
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

    #[test]
    fn own_type_method_env_delegates_to_semantic_layer() {
        if !built_in_facts_are_served() {
            return;
        }
        let metadata = ModuleMetadata {
            module_type: bsl_metadata::ModuleType::ObjectModule,
            execution_context: None,
            common_module: None,
            mdo: Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(
                bsl_metadata::MdoType::Catalog,
                "Проба",
            ))),
            register: None,
            command: None,
            http_service: None,
            web_service: None,
            integration_service: None,
            form: None,
        };
        assert!(own_type_method_env(&metadata, "Записать", None, None).is_some());
        assert_eq!(own_type_method_env(&metadata, "СоздатьЭлемент", None, None), None);
    }
}
