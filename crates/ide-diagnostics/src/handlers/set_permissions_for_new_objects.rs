use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use ide_db::TextRange;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Vulnerability,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::ManagedApplicationModule],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text("namesFullAccessRole"),
    ],
};

const DEFAULT_FULL_ACCESS_ROLES: &str = "FullAccess,ПолныеПрава";

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::SetPermissionsForNewObjects;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    if !is_managed_application_module(ctx) {
        return Vec::new();
    }

    let allowed_roles = get_allowed_roles(ctx);

    let mut diagnostics = Vec::new();

    for role in ctx.main_roles() {
        let is_full_access = allowed_roles.contains(&role.name().fold_lower());
        if is_full_access {
            if role.data().set_for_new_objects_known() == Some(false) {
                diagnostics.push(create_diagnostic(
                    ctx,
                    format!(
                        "У роли \"{}\" должен быть установлен флаг \"Устанавливать права для новых объектов\"",
                        role.name()
                    ),
                    code,
                ));
            }
            if role.data().set_for_attributes_by_default_known() == Some(false) {
                diagnostics.push(create_diagnostic(
                    ctx,
                    format!(
                        "У роли \"{}\" должен быть установлен флаг \"Устанавливать права для реквизитов и табличных частей по умолчанию\"",
                        role.name()
                    ),
                    code,
                ));
            }
        } else if role.data().set_for_new_objects_known() == Some(true) {
            diagnostics.push(create_diagnostic(
                ctx,
                format!(
                    "У роли \"{}\" не должен быть установлен флаг \"Устанавливать права для новых объектов\"",
                    role.name()
                ),
                code,
            ));
        }
    }

    diagnostics
}

fn is_managed_application_module(ctx: &DiagnosticsContext) -> bool {
    let file_path = match ctx.file_path() {
        Some(path) => path,
        None => return false,
    };

    bsl_conventions::path_ends_with_config_module(
        &file_path,
        bsl_conventions::ConventionalName::ManagedApplicationModule,
    )
}

fn get_allowed_roles(ctx: &DiagnosticsContext) -> FxHashSet<String> {
    let names_str = ctx
        .config
        .get_string(DiagnosticCode::SetPermissionsForNewObjects, "namesFullAccessRole")
        .unwrap_or(DEFAULT_FULL_ACCESS_ROLES);

    names_str.split(',').map(|s| s.trim().fold_lower()).filter(|s| !s.is_empty()).collect()
}

fn create_diagnostic(
    ctx: &DiagnosticsContext,
    message: String,
    code: DiagnosticCode,
) -> Diagnostic {
    let file_text = ctx.file_text();
    let file_len = file_text.len();

    let end_offset = std::cmp::min(9, file_len);
    let range = TextRange::new(0.into(), (end_offset as u32).into());

    Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::format_diags;
    use crate::DiagnosticsConfig;
    use expect_test::expect;
    use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use ide_db::RootDatabaseImpl;
    use std::path::PathBuf;
    use vfs::{FileId, FileSet, VfsPath};
    fn check_diagnostic(code: &str, fixtures_dir: &str) -> (Vec<Diagnostic>, String) {
        let mut db = RootDatabaseImpl::new();

        let workspace_root = PathBuf::from(fixtures_dir);

        let mut file_set = FileSet::default();

        let file_id = FileId(0);
        let module_path =
            VfsPath::new(format!("{}/Ext/ManagedApplicationModule.bsl", fixtures_dir));
        file_set.insert(file_id, module_path);

        let source_root_id = SourceRootId(0);
        let source_root = SourceRoot::new_local(file_set);

        db.set_source_root(source_root_id, source_root);
        db.set_file_source_root(file_id, source_root_id);
        db.set_file_text(file_id, code);

        let configuration_path_input = ide_db::metadata::ConfigurationPathInput::new(
            &db,
            workspace_root.to_string_lossy().to_string(),
            0,
        );

        let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));
        let config = DiagnosticsConfig::default();
        let ctx = DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = check(&ctx);
        (diagnostics, code.to_string())
    }

    fn check_diagnostic_with_listed_role_substrate(
        code: &str,
        fixtures_dir: &str,
    ) -> (Vec<Diagnostic>, String) {
        use ide_db::metadata::{MetadataListingData, RoleEntry};

        let mut db = RootDatabaseImpl::new();

        let workspace_root = PathBuf::from(fixtures_dir);

        let mut file_set = FileSet::default();

        let file_id = FileId(0);
        let module_path =
            VfsPath::new(format!("{}/Ext/ManagedApplicationModule.bsl", fixtures_dir));
        file_set.insert(file_id, module_path);

        let source_root_id = SourceRootId(0);
        let source_root = SourceRoot::new_local(file_set);

        db.set_source_root(source_root_id, source_root);
        db.set_file_source_root(file_id, source_root_id);
        db.set_file_text(file_id, code);

        let role_main = FileId(1);
        let role_rights = FileId(2);
        let mut metadata_file_set = FileSet::default();
        metadata_file_set
            .insert(role_main, VfsPath::new(format!("{}/Roles/Роль1.xml", fixtures_dir)));
        metadata_file_set.insert(
            role_rights,
            VfsPath::new(format!("{}/Roles/Роль1/Ext/Rights.xml", fixtures_dir)),
        );
        db.set_source_root(SourceRootId(1), SourceRoot::new_local(metadata_file_set));
        db.set_file_source_root(role_main, SourceRootId(1));
        db.set_file_source_root(role_rights, SourceRootId(1));
        db.set_file_text(
            role_main,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000091">
        <Properties>
            <Name>Роль1</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#,
        );
        db.set_file_text(
            role_rights,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.10">
    <setForNewObjects>true</setForNewObjects>
    <object>
        <name>Catalog.Контрагенты</name>
        <right>
            <name>Read</name>
            <value>true</value>
        </right>
    </object>
</Rights>"#,
        );

        db.set_all_config_paths(vec![(None, workspace_root.clone())], None);
        db.set_metadata_listing(
            &workspace_root.to_string_lossy(),
            MetadataListingData {
                common_attributes: Vec::new(),
                document_journals: Vec::new(),
                document_journals_incomplete: false,
                entries: Vec::new(),
                defined_types: Vec::new(),
                common_modules: Vec::new(),
                event_subscriptions: Vec::new(),
                scheduled_jobs: Vec::new(),
                roles: vec![RoleEntry {
                    name: "Роль1".to_string(),
                    main: role_main,
                    rights: Some(role_rights),
                }],
                http_services: Vec::new(),
                web_services: Vec::new(),
                integration_services: Vec::new(),
                subsystems: Vec::new(),
            },
        );

        let configuration_path_input = ide_db::metadata::ConfigurationPathInput::new(
            &db,
            workspace_root.to_string_lossy().to_string(),
            0,
        );

        let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));
        let config = DiagnosticsConfig::default();
        let ctx = DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = check(&ctx);
        (diagnostics, code.to_string())
    }

    #[test]
    fn test_set_permissions_for_new_objects() {
        let fixtures_dir =
            concat!(env!("CARGO_MANIFEST_DIR"), "/test_data/set_permissions_for_new_objects");

        let code = "//test - ManagedApplicationModule";
        let (diagnostics, file_content) = check_diagnostic(code, fixtures_dir);

        expect![[r#"
            SetPermissionsForNewObjects @ 1:1..1:10
              message: У роли "Роль1" не должен быть установлен флаг "Устанавливать права для новых объектов"
              severity: Critical"#]].assert_eq(&format_diags(&file_content, &diagnostics));
    }

    #[test]
    fn test_set_permissions_for_new_objects_with_listed_role_substrate() {
        let fixtures_dir =
            concat!(env!("CARGO_MANIFEST_DIR"), "/test_data/set_permissions_for_new_objects");

        let code = "//test - ManagedApplicationModule";
        let (diagnostics, file_content) =
            check_diagnostic_with_listed_role_substrate(code, fixtures_dir);

        expect![[r#"
            SetPermissionsForNewObjects @ 1:1..1:10
              message: У роли "Роль1" не должен быть установлен флаг "Устанавливать права для новых объектов"
              severity: Critical"#]].assert_eq(&format_diags(&file_content, &diagnostics));
    }

    #[test]
    fn test_not_managed_application_module() {
        let fixtures_dir =
            concat!(env!("CARGO_MANIFEST_DIR"), "/test_data/set_permissions_for_new_objects");

        let mut db = RootDatabaseImpl::new();

        let vfs_path = VfsPath::new(format!("{}/CommonModules/Test/Ext/Module.bsl", fixtures_dir));

        let mut file_set = FileSet::default();
        let file_id = FileId(0);
        file_set.insert(file_id, vfs_path);

        let source_root_id = SourceRootId(0);
        let source_root = SourceRoot::new_local(file_set);

        db.set_source_root(source_root_id, source_root);
        db.set_file_source_root(file_id, source_root_id);
        db.set_file_text(file_id, "Процедура Тест()\nКонецПроцедуры");

        let provider = ide_db::SalsaProvider::new(&db, None);
        let config = DiagnosticsConfig::default();
        let ctx = DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = check(&ctx);

        expect![[r#""#]].assert_eq(&format_diags("Процедура Тест()\nКонецПроцедуры", &diagnostics));
    }

    #[test]
    fn test_custom_allowed_roles() {
        let fixtures_dir =
            concat!(env!("CARGO_MANIFEST_DIR"), "/test_data/set_permissions_for_new_objects");

        let mut db = RootDatabaseImpl::new();

        let workspace_root = PathBuf::from(fixtures_dir);

        let mut file_set = FileSet::default();

        let file_id = FileId(0);
        let module_path =
            VfsPath::new(format!("{}/Ext/ManagedApplicationModule.bsl", fixtures_dir));
        file_set.insert(file_id, module_path);

        let source_root_id = SourceRootId(0);
        let source_root = SourceRoot::new_local(file_set);

        db.set_source_root(source_root_id, source_root);
        db.set_file_source_root(file_id, source_root_id);
        db.set_file_text(file_id, "//test");

        let configuration_path_input = ide_db::metadata::ConfigurationPathInput::new(
            &db,
            workspace_root.to_string_lossy().to_string(),
            0,
        );

        let provider = ide_db::SalsaProvider::new(&db, Some(configuration_path_input));

        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::SetPermissionsForNewObjects,
            serde_json::json!({"namesFullAccessRole": "Роль2"}),
        );

        let ctx = DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = check(&ctx);

        expect![[r#"
            SetPermissionsForNewObjects @ 1:1..1:7
              message: У роли "ПолныеПрава" не должен быть установлен флаг "Устанавливать права для новых объектов"
              severity: Critical
            SetPermissionsForNewObjects @ 1:1..1:7
              message: У роли "Роль1" не должен быть установлен флаг "Устанавливать права для новых объектов"
              severity: Critical
            SetPermissionsForNewObjects @ 1:1..1:7
              message: У роли "Роль2" должен быть установлен флаг "Устанавливать права для новых объектов"
              severity: Critical
            SetPermissionsForNewObjects @ 1:1..1:7
              message: У роли "Роль2" должен быть установлен флаг "Устанавливать права для реквизитов и табличных частей по умолчанию"
              severity: Critical"#]].assert_eq(&format_diags("//test", &diagnostics));
    }

    #[test]
    fn test_full_access_role_requires_new_objects_and_attributes_by_default() {
        use ide_db::metadata::{MetadataListingData, RoleEntry};

        let make_role_test = |role_name: &str, rights_xml: &str| {
            let mut db = RootDatabaseImpl::new();
            let root = PathBuf::from("/virtual_roles_test");
            let file_id = FileId(0);
            let mut fs0 = FileSet::default();
            fs0.insert(
                file_id,
                VfsPath::new("/virtual_roles_test/Ext/ManagedApplicationModule.bsl"),
            );
            db.set_source_root(SourceRootId(0), SourceRoot::new_local(fs0));
            db.set_file_source_root(file_id, SourceRootId(0));
            db.set_file_text(file_id, "//test");

            let role_main = FileId(1);
            let role_rights = FileId(2);
            let mut fs1 = FileSet::default();
            fs1.insert(
                role_main,
                VfsPath::new(format!("/virtual_roles_test/Roles/{role_name}.xml")),
            );
            fs1.insert(
                role_rights,
                VfsPath::new(format!("/virtual_roles_test/Roles/{role_name}/Ext/Rights.xml")),
            );
            db.set_source_root(SourceRootId(1), SourceRoot::new_local(fs1));
            db.set_file_source_root(role_main, SourceRootId(1));
            db.set_file_source_root(role_rights, SourceRootId(1));
            db.set_file_text(
                role_main,
                &format!(
                    r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<Role uuid="00000000-0000-0000-0000-000000000099"><Properties><Name>{role_name}</Name></Properties></Role>
</MetaDataObject>"#
                ),
            );
            db.set_file_text(role_rights, rights_xml);
            db.set_all_config_paths(vec![(None, root.clone())], None);
            db.set_metadata_listing(
                "/virtual_roles_test",
                MetadataListingData {
                    common_attributes: Vec::new(),
                    document_journals: Vec::new(),
                    document_journals_incomplete: false,
                    entries: Vec::new(),
                    defined_types: Vec::new(),
                    common_modules: Vec::new(),
                    event_subscriptions: Vec::new(),
                    scheduled_jobs: Vec::new(),
                    roles: vec![RoleEntry {
                        name: role_name.to_string(),
                        main: role_main,
                        rights: Some(role_rights),
                    }],
                    http_services: Vec::new(),
                    web_services: Vec::new(),
                    integration_services: Vec::new(),
                    subsystems: Vec::new(),
                },
            );
            let cfg_input = ide_db::metadata::ConfigurationPathInput::new(
                &db,
                "/virtual_roles_test".to_string(),
                0,
            );
            let provider = ide_db::SalsaProvider::new(&db, Some(cfg_input));
            let config = DiagnosticsConfig::default();
            let ctx = DiagnosticsContext::new(&config, file_id, &provider);
            check(&ctx)
        };

        let missing_attrs = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.20">
<setForNewObjects>true</setForNewObjects>
<setForAttributesByDefault>false</setForAttributesByDefault>
</Rights>"#;
        let diags = make_role_test("FullAccess", missing_attrs);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("реквизитов и табличных частей по умолчанию"));

        let missing_both = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.20">
<setForNewObjects>false</setForNewObjects>
<setForAttributesByDefault>false</setForAttributesByDefault>
</Rights>"#;
        let diags = make_role_test("полныеправа", missing_both);
        assert_eq!(diags.len(), 2, "{diags:?}");

        let ok = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.20">
<setForNewObjects>true</setForNewObjects>
<setForAttributesByDefault>true</setForAttributesByDefault>
</Rights>"#;
        assert!(make_role_test("ПолныеПрава", ok).is_empty());

        let numeric_ok = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.20">
<setForNewObjects>1</setForNewObjects>
<setForAttributesByDefault>1</setForAttributesByDefault>
</Rights>"#;
        assert!(make_role_test("ПолныеПрава", numeric_ok).is_empty());

        let invalid_attr = r#"<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.20">
<setForNewObjects>true</setForNewObjects>
<setForAttributesByDefault>invalid</setForAttributesByDefault>
</Rights>"#;
        assert!(make_role_test("ПолныеПрава", invalid_attr).is_empty());
    }

    #[test]
    fn test_missing_rights_xml_on_full_access_role_does_not_false_positive() {
        use ide_db::metadata::{MetadataListingData, RoleEntry};

        let mut db = RootDatabaseImpl::new();
        let root = PathBuf::from("/virtual_missing_rights");
        let file_id = FileId(0);
        let mut fs0 = FileSet::default();
        fs0.insert(
            file_id,
            VfsPath::new("/virtual_missing_rights/Ext/ManagedApplicationModule.bsl"),
        );
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(fs0));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, "//test");

        let role_main = FileId(1);
        let mut fs1 = FileSet::default();
        fs1.insert(role_main, VfsPath::new("/virtual_missing_rights/Roles/ПолныеПрава.xml"));
        db.set_source_root(SourceRootId(1), SourceRoot::new_local(fs1));
        db.set_file_source_root(role_main, SourceRootId(1));
        db.set_file_text(
            role_main,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<Role uuid="00000000-0000-0000-0000-000000000099"><Properties><Name>ПолныеПрава</Name></Properties></Role>
</MetaDataObject>"#,
        );
        db.set_all_config_paths(vec![(None, root)], None);
        db.set_metadata_listing(
            "/virtual_missing_rights",
            MetadataListingData {
                common_attributes: Vec::new(),
                document_journals: Vec::new(),
                document_journals_incomplete: false,
                entries: Vec::new(),
                defined_types: Vec::new(),
                common_modules: Vec::new(),
                event_subscriptions: Vec::new(),
                scheduled_jobs: Vec::new(),
                roles: vec![RoleEntry {
                    name: "ПолныеПрава".to_string(),
                    main: role_main,
                    rights: None,
                }],
                http_services: Vec::new(),
                web_services: Vec::new(),
                integration_services: Vec::new(),
                subsystems: Vec::new(),
            },
        );
        let cfg_input = ide_db::metadata::ConfigurationPathInput::new(
            &db,
            "/virtual_missing_rights".to_string(),
            0,
        );
        let provider = ide_db::SalsaProvider::new(&db, Some(cfg_input));
        let config = DiagnosticsConfig::default();
        let ctx = DiagnosticsContext::new(&config, file_id, &provider);
        assert!(check(&ctx).is_empty());
    }
}
