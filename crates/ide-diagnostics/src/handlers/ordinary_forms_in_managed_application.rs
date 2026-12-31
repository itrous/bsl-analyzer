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
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }
    let Some(path) = ctx.file_path() else {
        return Vec::new();
    };
    if !bsl_conventions::path_ends_with_config_module(&path, ConventionalName::SessionModule)
        && !bsl_conventions::path_ends_with_config_module(
            &path,
            ConventionalName::ManagedApplicationModule,
        )
    {
        return Vec::new();
    }
    // The last visible configuration is the one that owns the module. The setting belongs to the
    // main configuration, so an extension (registered as an extension or opened directly as the
    // project root) is not the place to report it.
    let visible = ctx.visible_configurations();
    let Some(own) = visible
        .last()
        .filter(|it| it.config.name.is_none() && !it.config.configuration.is_extension())
    else {
        return Vec::new();
    };
    let configuration = &own.config.configuration;
    if configuration.default_run_mode().map(str::trim) != Some("ManagedApplication")
        || !configuration.use_ordinary_form_in_managed_application()
    {
        return Vec::new();
    }
    // The session module of `own.root` in its active storage format carries the finding; without
    // one, its managed application module does. Anchoring through `resolve_config_module_file`
    // keeps nested copies and stale files from another layout silent, and `OrdinaryAppSupport`
    // only suppresses this rule on the session module where that rule actually runs.
    if let Some(session_id) =
        ctx.resolve_config_module_file(&own.root, ConventionalName::SessionModule)
    {
        if session_id != ctx.file_id {
            return Vec::new();
        }
        if ctx.config.ordinary_app_support
            && !ctx.is_disabled_with_metadata(DiagnosticCode::OrdinaryAppSupport)
        {
            return Vec::new();
        }
    } else if ctx.resolve_config_module_file(&own.root, ConventionalName::ManagedApplicationModule)
        != Some(ctx.file_id)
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

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_config_files, check_config_files_with_config};
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};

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

    #[test]
    fn deduplicates_session_module_case_insensitively() {
        let properties = format!("{ORDINARY_FORMS}{MANAGED}");
        for session in ["Ext/sessionmodule.bsl", "ext/SESSIONMODULE.BSL"] {
            let header = format!(
                "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{properties}\
                 </Properties><ChildObjects/></Configuration></MetaDataObject>"
            );
            let files =
                [("Configuration.xml", header.as_str()), (session, CODE), (APPLICATION, CODE)];
            let on_session: Vec<_> = check_config_files(&files, session)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .collect();
            let on_app: Vec<_> = check_config_files(&files, APPLICATION)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .collect();
            assert_eq!((on_session.len(), on_app.len()), (1, 0), "{session}");
        }
    }

    #[test]
    fn ordinary_app_support_defers_only_on_session_module() {
        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{ORDINARY_FORMS}{MANAGED}\
             </Properties><ChildObjects/></Configuration></MetaDataObject>"
        );
        let with_support =
            DiagnosticsConfig { ordinary_app_support: true, ..DiagnosticsConfig::all_enabled() };

        // Session module present: `OrdinaryAppSupport` reports the setting, this rule stays silent.
        let on_session = check_config_files_with_config(
            &[("Configuration.xml", header.as_str()), (SESSION, CODE)],
            SESSION,
            &with_support,
        );
        assert!(on_session.iter().any(|d| d.code == DiagnosticCode::OrdinaryAppSupport));
        assert!(on_session
            .iter()
            .all(|d| d.code != DiagnosticCode::OrdinaryFormsInManagedApplication));

        // No session module: `OrdinaryAppSupport` cannot run on `ManagedApplicationModule`,
        // so `OrdinaryFormsInManagedApplication` still reports the setting there.
        let on_app_only = check_config_files_with_config(
            &[("Configuration.xml", header.as_str()), (APPLICATION, CODE)],
            APPLICATION,
            &with_support,
        );
        assert!(on_app_only.iter().all(|d| d.code != DiagnosticCode::OrdinaryAppSupport));
        assert_eq!(
            on_app_only
                .iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .count(),
            1
        );

        // `OrdinaryAppSupport` explicitly disabled: this rule reports on `SessionModule`.
        let mut support_disabled = with_support;
        support_disabled.disabled.push(DiagnosticCode::OrdinaryAppSupport);
        let on_session_disabled = check_config_files_with_config(
            &[("Configuration.xml", header.as_str()), (SESSION, CODE)],
            SESSION,
            &support_disabled,
        );
        assert_eq!(
            on_session_disabled
                .iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .count(),
            1
        );
    }

    #[test]
    fn stays_silent_on_extension_root_and_nested_copies() {
        let ext_props = format!(
            "<ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>\
             {ORDINARY_FORMS}{MANAGED}"
        );
        assert!(check(&ext_props, &[SESSION], SESSION).is_empty());
        assert!(check(&ext_props, &[APPLICATION], APPLICATION).is_empty());

        let properties = format!("{ORDINARY_FORMS}{MANAGED}");
        let nested_session = "Tests/Fixtures/Ext/SessionModule.bsl";
        let nested_app = "Tests/Fixtures/Ext/ManagedApplicationModule.bsl";
        assert!(check(&properties, &[SESSION, nested_session], nested_session).is_empty());
        assert!(check(&properties, &[nested_session], nested_session).is_empty());
        assert!(check(&properties, &[nested_app], nested_app).is_empty());
    }

    #[test]
    fn reports_only_in_active_storage_format() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001">
  <name>Тест</name>
  <defaultRunMode>ManagedApplication</defaultRunMode>
  <useOrdinaryFormInManagedApplication>true</useOrdinaryFormInManagedApplication>
</mdclass:Configuration>"#;
        let edt_session = "Configuration/sessionmodule.bsl";
        let edt_app = "Configuration/ManagedApplicationModule.bsl";

        // EDT root with leftover Designer `Ext/SessionModule.bsl`: active EDT session module wins.
        let with_leftover_session = [
            ("Configuration/Configuration.mdo", mdo),
            (edt_session, CODE),
            (edt_app, CODE),
            (SESSION, CODE),
        ];
        let counts = [edt_session, edt_app, SESSION].map(|p| {
            check_config_files(&with_leftover_session, p)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .count()
        });
        assert_eq!(counts, [1, 0, 0]);

        // EDT root without session module, with leftover Designer `Ext/ManagedApplicationModule.bsl`:
        // active EDT managed application module carries the finding even with `ordinaryAppSupport`.
        let with_leftover_app =
            [("Configuration/Configuration.mdo", mdo), (edt_app, CODE), (APPLICATION, CODE)];
        let with_support =
            DiagnosticsConfig { ordinary_app_support: true, ..DiagnosticsConfig::all_enabled() };
        let app_counts = [edt_app, APPLICATION].map(|p| {
            check_config_files_with_config(&with_leftover_app, p, &with_support)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .count()
        });
        assert_eq!(app_counts, [1, 0]);

        // Designer root with leftover EDT `Configuration/SessionModule.bsl`: active Designer module wins.
        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{ORDINARY_FORMS}{MANAGED}\
             </Properties><ChildObjects/></Configuration></MetaDataObject>"
        );
        let designer_with_leftover_edt =
            [("Configuration.xml", header.as_str()), (APPLICATION, CODE), (edt_session, CODE)];
        let designer_counts = [APPLICATION, edt_session].map(|p| {
            check_config_files(&designer_with_leftover_edt, p)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::OrdinaryFormsInManagedApplication)
                .count()
        });
        assert_eq!(designer_counts, [1, 0]);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_carrier_from_snapshot_when_configured_root_is_a_symlink() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::metadata::intern_configuration_path;
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let real_dir = stdx::test_temp::tempdir().expect("create real config dir");
        let alias_dir = stdx::test_temp::tempdir().expect("create alias dir");
        let real_root = std::fs::canonicalize(real_dir.path()).expect("canonicalize real root");
        let link_root = alias_dir.path().join("link");
        std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink config root");

        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{ORDINARY_FORMS}{MANAGED}\
             </Properties><ChildObjects/></Configuration></MetaDataObject>"
        );
        std::fs::write(real_root.join("Configuration.xml"), &header).expect("write config");
        std::fs::create_dir_all(real_root.join("Ext")).expect("create Ext");
        std::fs::write(real_root.join(SESSION), CODE).expect("write session module");
        std::fs::create_dir_all(real_root.join("Configuration")).expect("create Configuration");
        std::fs::write(real_root.join("Configuration/SessionModule.bsl"), CODE)
            .expect("write stale EDT session module");

        let nested = real_root.join("Tests");
        std::fs::create_dir_all(nested.join("Ext")).expect("create nested Ext");
        std::fs::write(nested.join(SESSION), CODE).expect("write nested session module");
        std::fs::create_dir_all(nested.join("Configuration")).expect("create nested Configuration");
        std::fs::write(nested.join("Configuration/Configuration.mdo"), "<Configuration/>")
            .expect("write nested EDT header");

        let mut db = RootDatabaseImpl::new();
        db.set_all_config_paths(vec![(None, link_root.clone())], None);
        let mut file_set = FileSet::default();
        file_set.insert(
            FileId(0),
            VfsPath::new(real_root.join(SESSION).to_string_lossy().into_owned()),
        );
        file_set
            .insert(FileId(1), VfsPath::new(nested.join(SESSION).to_string_lossy().into_owned()));
        file_set.insert(
            FileId(2),
            VfsPath::new(
                real_root.join("Configuration/SessionModule.bsl").to_string_lossy().into_owned(),
            ),
        );
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        for fid in [FileId(0), FileId(1), FileId(2)] {
            db.set_file_source_root(fid, SourceRootId(0));
            db.set_file_text(fid, CODE);
        }

        let config_path_input = intern_configuration_path(
            &db,
            &link_root.to_string_lossy(),
            db.config_root_revision_for_path(&link_root),
        );
        let provider = ide_db::SalsaProvider::new(&db, Some(config_path_input));
        let config = DiagnosticsConfig::all_enabled();
        let counts = || {
            [FileId(0), FileId(1), FileId(2)].map(|fid| {
                super::check(&crate::DiagnosticsContext::new(&config, fid, &provider)).len()
            })
        };
        assert_eq!(counts(), [1, 0, 0]);

        // Retargeting the symlink on disk (even to an EDT directory) after snapshot registration
        // must not shift the detected storage format or move the carrier.
        std::fs::remove_file(&link_root).expect("remove symlink");
        std::os::unix::fs::symlink(&nested, &link_root).expect("retarget symlink");
        assert_eq!(counts(), [1, 0, 0]);
    }

    #[cfg(unix)]
    #[test]
    fn honors_declared_symlink_exclusions_in_disk_format_fallback() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::metadata::intern_configuration_path;
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let real_dir = stdx::test_temp::tempdir().expect("create real config dir");
        let alias_dir = stdx::test_temp::tempdir().expect("create alias dir");
        let real_root = std::fs::canonicalize(real_dir.path()).expect("canonicalize real root");
        let link_root = alias_dir.path().join("link");
        std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink config root");

        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>{ORDINARY_FORMS}{MANAGED}\
             </Properties><ChildObjects/></Configuration></MetaDataObject>"
        );
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001">
  <name>Тест</name>
  <defaultRunMode>ManagedApplication</defaultRunMode>
  <useOrdinaryFormInManagedApplication>true</useOrdinaryFormInManagedApplication>
</mdclass:Configuration>"#;
        std::fs::write(real_root.join("Configuration.xml"), &header).expect("write config");
        std::fs::create_dir_all(real_root.join("Ext")).expect("create Ext");
        std::fs::write(real_root.join(SESSION), CODE).expect("write designer session module");
        std::fs::create_dir_all(real_root.join("Configuration")).expect("create Configuration");
        std::fs::write(real_root.join("Configuration/Configuration.mdo"), mdo).expect("write mdo");
        std::fs::write(real_root.join("Configuration/SessionModule.bsl"), CODE)
            .expect("write edt session module");

        let mut db = RootDatabaseImpl::new();
        let mut snapshot =
            ide_db::metadata::WorkspaceConfigsSnapshot::from_paths(vec![(None, link_root.clone())]);
        snapshot.source_exclusions = stdx::path_exclusion::ExcludedPaths::default()
            .with_patterns(alias_dir.path(), ["link/Configuration.xml"])
            .expect("compile exclude glob");
        db.set_workspace_configs_snapshot(snapshot);

        let mut file_set = FileSet::default();
        file_set.insert(
            FileId(0),
            VfsPath::new(real_root.join(SESSION).to_string_lossy().into_owned()),
        );
        file_set.insert(
            FileId(1),
            VfsPath::new(
                real_root.join("Configuration/SessionModule.bsl").to_string_lossy().into_owned(),
            ),
        );
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        for fid in [FileId(0), FileId(1)] {
            db.set_file_source_root(fid, SourceRootId(0));
            db.set_file_text(fid, CODE);
        }

        let config_path_input = intern_configuration_path(
            &db,
            &link_root.to_string_lossy(),
            db.config_root_revision_for_path(&link_root),
        );
        let provider = ide_db::SalsaProvider::new(&db, Some(config_path_input));
        let config = DiagnosticsConfig::all_enabled();
        let counts = [FileId(0), FileId(1)].map(|fid| {
            super::check(&crate::DiagnosticsContext::new(&config, fid, &provider)).len()
        });
        assert_eq!(counts, [0, 1]);
    }
}
