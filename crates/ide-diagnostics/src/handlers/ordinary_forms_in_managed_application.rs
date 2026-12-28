use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_conventions::ConventionalName;
use bsl_metadata::ModuleType;
use ide_db::TextRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[ModuleType::SessionModule, ModuleType::ManagedApplicationModule],
    minutes_to_fix: 1,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious, MetadataTag::Unpredictable],
    can_locate_on_project: true,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Characters of the module that carry a finding about the configuration as a whole.
const MARKED_CHARS: usize = 14;

/// Reports a configuration that starts as a managed application and still opens ordinary forms
/// in it. A run mode the dump does not state is unknown and stays silent.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::OrdinaryFormsInManagedApplication;
    if ctx.is_disabled_with_metadata(code) || !carries_the_finding(ctx) {
        return Vec::new();
    }
    // `OrdinaryAppSupport` names the same property for a configuration that keeps both modes.
    if ctx.config.ordinary_app_support
        && !ctx.is_disabled_with_metadata(DiagnosticCode::OrdinaryAppSupport)
    {
        return Vec::new();
    }
    // The last visible configuration is the one that owns the module. The setting belongs to the
    // main configuration, so a module of an extension is not the place to report it.
    let visible = ctx.visible_configurations();
    let Some(own) = visible.last().filter(|it| it.config.name.is_none()) else {
        return Vec::new();
    };
    let configuration = &own.config.configuration;
    if configuration.default_run_mode().map(str::trim) != Some("ManagedApplication")
        || !configuration.use_ordinary_form_in_managed_application()
    {
        return Vec::new();
    }

    let end: usize = ctx.file_text().chars().take(MARKED_CHARS).map(char::len_utf8).sum();
    vec![Diagnostic {
        code,
        message: "Основной режим запуска конфигурации: «Управляемое приложение», но включено \
                  свойство «Использовать обычные формы в управляемом приложении». В толстом \
                  клиенте вместо управляемых форм откроются обычные. Выключите свойство"
            .to_string(),
        severity: ctx.severity(code),
        range: TextRange::new(0.into(), (end as u32).into()),
        tags: ctx.tags(code),
        fixes: vec![],
    }]
}

/// The session module carries the finding; without one the managed application module does.
fn carries_the_finding(ctx: &DiagnosticsContext) -> bool {
    let Some(path) = ctx.file_path() else { return false };
    let is = |name| bsl_conventions::path_ends_with_config_module(&path, name);
    if is(ConventionalName::SessionModule) {
        return true;
    }
    if !is(ConventionalName::ManagedApplicationModule) {
        return false;
    }
    let session = std::path::Path::new(&path)
        .with_file_name(ConventionalName::SessionModule.canonical())
        .to_string_lossy()
        .into_owned();
    ctx.resolve_vfs_path(ctx.source_root_id(), &vfs::VfsPath::new(session)).is_none()
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_config_files;
    use crate::{Diagnostic, DiagnosticCode};

    const SESSION: &str = "Ext/SessionModule.bsl";
    const APPLICATION: &str = "Ext/ManagedApplicationModule.bsl";
    const CODE: &str = "Процедура ПриНачалеРаботы()\nКонецПроцедуры\n";

    fn check(properties: &str, modules: &[&str], checked: &str) -> Vec<Diagnostic> {
        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{properties}\
             </Properties><ChildObjects/></Configuration></MetaDataObject>"
        );
        let mut files = vec![("Configuration.xml", header.as_str())];
        files.extend(modules.iter().map(|module| (*module, CODE)));
        check_config_files(&files, checked)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
            .collect()
    }

    const MANAGED: &str = "<DefaultRunMode>ManagedApplication</DefaultRunMode>";
    const ORDINARY_FORMS: &str =
        "<UseOrdinaryFormInManagedApplication>true</UseOrdinaryFormInManagedApplication>";

    #[test]
    fn reports_ordinary_forms_of_a_managed_application_once() {
        let properties = format!("{ORDINARY_FORMS}{MANAGED}");
        for (modules, checked, expected) in [
            (&[SESSION][..], SESSION, 1),
            (&[APPLICATION][..], APPLICATION, 1),
            (&[SESSION, APPLICATION][..], SESSION, 1),
            (&[SESSION, APPLICATION][..], APPLICATION, 0),
        ] {
            let found = check(&properties, modules, checked);
            assert_eq!(found.len(), expected, "{modules:?} {checked}: {found:#?}");
        }
    }

    #[test]
    fn stays_silent_for_another_run_mode_or_managed_forms_only() {
        for properties in [
            MANAGED.to_string(),
            ORDINARY_FORMS.to_string(),
            format!("{ORDINARY_FORMS}<DefaultRunMode>OrdinaryApplication</DefaultRunMode>"),
            format!(
                "{MANAGED}<UseOrdinaryFormInManagedApplication>false\
                 </UseOrdinaryFormInManagedApplication>"
            ),
        ] {
            let found = check(&properties, &[SESSION], SESSION);
            assert!(found.is_empty(), "{properties}: {found:#?}");
        }
    }
}
