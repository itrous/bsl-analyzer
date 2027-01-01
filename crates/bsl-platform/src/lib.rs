mod call_effects;
pub mod callback_description;
pub mod capability;
mod db;
pub mod deprecation;
mod element_names;
pub mod event_handlers;
mod global_catalog;
mod global_function_additions;
pub mod help;
mod parameter_series;
mod platform_variants;
pub mod security;
mod snapshot;
pub mod standard_mdo_attributes;
mod system_enum_environments;
mod types;

mod overlays;

#[allow(warnings, reason = "generated tables are not written to be linted")]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/generated.rs"));

    use super::types::*;
}

pub use standard_mdo_attributes::{
    is_placeholder_property_name, standard_attribute_english_alias_matches,
    standard_attributes_for, AttrValueKind, MdoTemplateKind, ObjectView, PresenceCondition,
    StandardAttrSpec, StandardKind,
};

pub use call_effects::{CallValueEffect, CallValueEffectTarget};
pub use callback_description::{
    bundled_callback_description_slots, callback_description_slots_for_parameters,
    callback_description_type_spelling_keys, has_callback_description_constructor_facts,
    is_callback_description_compatibility_type_name, is_callback_description_type_name,
    CallbackDescriptionSlots,
};
pub use db::{
    docs_gap_synthesized_member_types, find_prefixed_method, find_prefixed_methods,
    method_display_names, PlatformData, PlatformDataInner, GLOBAL_CONTEXT_OWNER,
    LEGACY_GLOBAL_FUNCTION_EN_ALIASES,
};
pub use global_catalog::{
    PlatformCatalogStatus, PlatformGlobalCatalog, PlatformGlobalCatalogMetadata,
    PlatformGlobalKind, PlatformGlobalSymbol, PlatformSymbolCapabilities, PlatformVersion,
    PlatformVersionParseError,
};
pub use help::{
    active_platform_help_request, install_platform_help, install_platform_help_with, is_url_like,
    redact_url, InstallOutcome, PlatformHelp, PlatformHelpOrigin, PlatformHelpRequest,
    PlatformHelpSourceKind, PlatformHelpStatus, RestartRequired, BUNDLED_PLATFORM_VERSION,
    CORPUS_ENV,
};
pub use parameter_series::ParameterSeries;
pub use platform_variants::{is_abstract_platform_family, is_platform_type_variant_of};
pub use snapshot::{
    AttestedSurfaces, MemberSurface, MemberSurfaceAttestation, ParameterPassingAttestationRecord,
    PlatformSnapshot, SnapshotDecodeError,
};
pub use types::*;

/// Capability witness that the carried snapshot is the process-wide bootstrapped
/// [`PlatformDataInner::instance`]. Entrypoints obtain it once after bootstrap and inject it
/// into runtime layers whose semantic and cache substrates share the process snapshot, making
/// cross-layer snapshot drift unrepresentable.
#[derive(Clone, Copy)]
pub struct ProcessPlatform(&'static PlatformDataInner);

impl ProcessPlatform {
    /// Obtain the active process-wide platform snapshot (entrypoint / test boundary only).
    pub fn instance() -> Self {
        Self(PlatformDataInner::instance())
    }

    pub fn as_data(self) -> &'static PlatformDataInner {
        self.0
    }

    pub fn snapshot_fingerprint(self) -> u64 {
        self.0.snapshot_fingerprint()
    }
}

pub fn split_type_alternatives(raw: &str) -> Vec<&str> {
    raw.split([',', ';']).map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Decodes HTML entities stored inside platform corpus placeholder names
/// (for example `AccountingRegisterRecordSet.&lt;Accounting register name&gt;`)
/// into their display form (`AccountingRegisterRecordSet.<Accounting register name>`).
pub fn display_type_name(raw: &str) -> std::borrow::Cow<'_, str> {
    if !raw.contains('&') {
        return std::borrow::Cow::Borrowed(raw);
    }
    std::borrow::Cow::Owned(raw.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_data_loads() {
        let data = PlatformData::instance();

        let types = data.all_types();
        let methods = data.all_methods();

        println!("Loaded {} types and {} methods", types.len(), methods.len());
    }

    #[test]
    fn split_type_alternatives_handles_comma_semicolon_and_trailing_garbage() {
        assert_eq!(split_type_alternatives("Число"), vec!["Число"]);
        assert_eq!(split_type_alternatives("Число, Строка"), vec!["Число", "Строка"]);
        assert_eq!(split_type_alternatives("Форма ; Элемент"), vec!["Форма", "Элемент"]);
        assert_eq!(split_type_alternatives("Метаданные, Массив ;"), vec!["Метаданные", "Массив"],);
        assert!(split_type_alternatives(", ,").is_empty());
        assert!(split_type_alternatives("").is_empty());
    }

    #[test]
    fn display_type_name_decodes_html_entities_and_borrows_plain_names() {
        assert!(matches!(display_type_name("Массив"), std::borrow::Cow::Borrowed("Массив")));
        assert_eq!(
            display_type_name("AccountingRegisterRecordSet.&lt;Accounting register name&gt;"),
            "AccountingRegisterRecordSet.<Accounting register name>"
        );
        assert_eq!(display_type_name("A &amp; B"), "A & B");
    }

    #[test]
    fn test_bilingual_lookup() {
        let data = PlatformData::instance();

        if data.all_types().is_empty() {
            println!("Skipping test: no platform data available");
            return;
        }

        for ty in data.all_types() {
            assert!(
                data.get_type(&ty.name).is_some(),
                "Failed to find type by Russian name: {}",
                ty.name
            );
            assert!(
                data.get_type(&ty.english_name).is_some(),
                "Failed to find type by English name: {}",
                ty.english_name
            );
        }
    }
}
