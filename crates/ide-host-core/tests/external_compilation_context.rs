use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
};

use base_db::{SourceDatabase, SourceRoot, BSL_SOURCE_ROOT};
use ide::{DiagnosticCode, DiagnosticsConfig};
use ide_db::RootDatabaseImpl;
use ide_host_core::{AnalysisHost, VfsWrite};
use project_model::Project;
use vfs::{FileId, FileSet, Vfs, VfsPath};

#[path = "external_compilation_context/deprecated_replacements.rs"]
mod deprecated_replacements;
#[path = "external_compilation_context/method_declaration_conflicts.rs"]
mod method_declaration_conflicts;
#[path = "external_compilation_context/replacement_proofs.rs"]
mod replacement_proofs;

struct TestVfs(RefCell<Vfs>);
impl VfsWrite for TestVfs {
    fn with_write<R>(&self, f: impl FnOnce(&mut Vfs) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn configuration(root: &Path, name: &str, mode: &str, compatibility: &str) {
    write(
        root,
        "Configuration.xml",
        &format!(
            r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>{name}</Name><DefaultRunMode>{mode}</DefaultRunMode><CompatibilityMode>{compatibility}</CompatibilityMode><UseOrdinaryFormInManagedApplication>false</UseOrdinaryFormInManagedApplication></Properties></Configuration></MetaDataObject>"#
        ),
    );
    write(
        root,
        &format!("Catalogs/{name}.xml"),
        &format!(
            r#"<MetaDataObject><Catalog uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>{name}</Name></Properties></Catalog></MetaDataObject>"#
        ),
    );
}

fn external(root: &Path, object: &str, code: &str) -> PathBuf {
    write(
        root,
        &format!("{object}.xml"),
        &format!(
            r#"<MetaDataObject><ExternalDataProcessor uuid="00000000-0000-0000-0000-000000000003"><Properties><Name>{object}</Name></Properties></ExternalDataProcessor></MetaDataObject>"#
        ),
    );
    let relative = format!("{object}/Ext/ObjectModule.bsl");
    write(root, &relative, code);
    root.join(relative)
}

fn project(root: &Path) -> Project {
    write(
        root,
        "bsl-analyzer.toml",
        r#"[source]
root = "modern"
externals = [
    { name = "LegacyObject", path = "legacy-external", configurationRoot = "legacy" },
    { name = "ModernObject", path = "modern-external", configuration_root = "modern" },
]
"#,
    );
    Project::new(root).expect("both declared main configurations are valid")
}

fn host(project: &Project, files: &[(PathBuf, &str)]) -> (AnalysisHost, TestVfs, Vec<FileId>) {
    let vfs = TestVfs(RefCell::new(Vfs::default()));
    let mut file_set = FileSet::default();
    let mut ids = Vec::new();
    for (path, _) in files {
        let path = VfsPath::from(path.clone());
        let id = vfs.with_write(|vfs| vfs.alloc_file_id(path.clone()));
        file_set.insert(id, path);
        ids.push(id);
    }
    let mut db = RootDatabaseImpl::new();
    db.set_workspace_configs_snapshot(ide_host_core::workspace_configs_from_project(project));
    db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(file_set));
    for (id, (_, text)) in ids.iter().zip(files) {
        db.set_file_source_root(*id, BSL_SOURCE_ROOT);
        db.set_file_text(*id, text);
    }
    ide_host_core::apply_project_settings_to_db(&mut db, &project.config, Some(project));
    let mut host = AnalysisHost::from_database(db);
    host.bootstrap_metadata_substrate(&vfs);
    (host, vfs, ids)
}

#[test]
fn explicit_external_owners_resolve_their_own_metadata_only() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "OrdinaryApplication", "Version8_2_16");
    let code = "Процедура Проверить()\nКонецПроцедуры";
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", code);
    let modern = external(&root.join("modern-external"), "ModernProcessor", code);
    let project = project(root);
    let (host, _, ids) = host(&project, &[(legacy, code), (modern, code)]);
    for (file, visible, hidden) in
        [(ids[0], "LegacyOnly", "ModernOnly"), (ids[1], "ModernOnly", "LegacyOnly")]
    {
        assert!(
            host.raw_database()
                .resolve_metadata_object_for_file(file, bsl_metadata::MdoType::Catalog, visible)
                .is_some(),
            "{visible} must resolve in its selected owner"
        );
        assert!(
            host.raw_database()
                .resolve_metadata_object_for_file(file, bsl_metadata::MdoType::Catalog, hidden)
                .is_none(),
            "{hidden} belongs to another owner"
        );
    }
    assert_eq!(
        project.source_roots().len(),
        3,
        "owner dependencies are not diagnostic subject roots"
    );
    assert_eq!(
        host.raw_database().designer_config_paths().len(),
        1,
        "the additional owner is not a designer extension"
    );
}

#[test]
fn same_named_external_objects_are_distinct_in_proven_different_owners() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "OrdinaryApplication", "Version8_2_16");
    external(&root.join("legacy-external"), "Shared", "");
    external(&root.join("modern-external"), "Shared", "");
    let project = project(root);
    assert_eq!(project.external_paths().len(), 2);
}

#[test]
fn ordinary_external_object_does_not_gain_an_unconditional_server_environment() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "OrdinaryApplication", "Version8_2_16");
    let code = "Процедура Проверить()\n    Параметр = ПараметрЗапуска;\n    ЗавершитьРаботуСистемы();\nКонецПроцедуры";
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", code);
    let modern = external(&root.join("modern-external"), "ModernProcessor", code);
    let project = project(root);
    let (host, _, ids) = host(&project, &[(legacy, code), (modern, code)]);
    let config = DiagnosticsConfig::all_enabled();
    let count = |id| {
        host.analysis()
            .diagnostics(id, &config)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnavailableInEnvironment)
            .count()
    };
    assert_eq!(count(ids[0]), 0, "ordinary external object compiles in its selected client");
    assert!(count(ids[1]) > 0, "managed/server control retains environment checks");
}

fn managed_form(root: &Path, object: &str, code: &str) -> PathBuf {
    write(
        root,
        &format!("{object}/Forms/Форма.xml"),
        r#"<MetaDataObject><Form uuid="00000000-0000-0000-0000-000000000004"><Properties><Name>Форма</Name><FormType>Managed</FormType></Properties></Form></MetaDataObject>"#,
    );
    write(
        root,
        &format!("{object}/Forms/Форма/Ext/Form.xml"),
        &format!(
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config"><Attributes><Attribute name="Объект" id="1"><Type><v8:Type>cfg:ExternalDataProcessorObject.{object}</v8:Type></Type><MainAttribute>true</MainAttribute></Attribute></Attributes></Form>"#
        ),
    );
    let path = format!("{object}/Forms/Форма/Ext/Form/Module.bsl");
    write(root, &path, code);
    root.join(path)
}

#[test]
fn converted_external_form_object_keeps_own_export_and_guard_scope() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "ManagedApplication", "Version8_2_16");
    let legacy_code = "#Если Сервер Или ТолстыйКлиентОбычноеПриложение Или ВнешнееСоединение Тогда\nПроцедура OldExport() Экспорт\nКонецПроцедуры\n#КонецЕсли\nПроцедура PrivateMethod()\nКонецПроцедуры\n#Если Клиент Тогда\nПроцедура ClientOnly() Экспорт\nКонецПроцедуры\n#КонецЕсли";
    let modern_code = "Процедура ModernExport() Экспорт\nКонецПроцедуры";
    let form_code = "&НаСервере\nПроцедура Проверить()\n    Значение = РеквизитФормыВЗначение(\"Объект\");\n    Значение.OldExport();\n    Значение.PrivateMethod();\n    Значение.ModernExport();\n    Значение.ClientOnly();\nКонецПроцедуры";
    let legacy = external(&root.join("legacy-external"), "Shared", legacy_code);
    let modern = external(&root.join("modern-external"), "Shared", modern_code);
    let form = managed_form(&root.join("legacy-external"), "Shared", form_code);
    let project = project(root);
    let (host, _, ids) =
        host(&project, &[(legacy, legacy_code), (modern, modern_code), (form, form_code)]);
    let analysis = host.analysis();
    let target = analysis
        .goto_definition(
            ids[2],
            (form_code.find("Значение.OldExport").unwrap() + "Значение.".len() + 2) as u32,
        )
        .expect("the converted value owns the external object's export");
    assert_eq!(target.file_id, ids[0]);
    let diagnostics = analysis.diagnostics(ids[2], &DiagnosticsConfig::all_enabled());
    let methods = diagnostics
        .iter()
        .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
        .map(|d| &d.message)
        .collect::<Vec<_>>();
    assert_eq!(methods.len(), 2, "private and foreign-owner methods only: {diagnostics:?}");
    assert!(methods.iter().any(|message| message.contains("PrivateMethod")), "{methods:?}");
    assert!(methods.iter().any(|message| message.contains("ModernExport")), "{methods:?}");
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::ModuleAccessibility
                && d.message.contains("ClientOnly")),
        "client guard remains unavailable to the server: {diagnostics:?}"
    );
}

#[test]
fn selected_owner_context_follows_prepared_headers_in_independent_views() {
    use hir::CompilationContextOrigin;
    use ide_host_core::{EditorView, WorkspaceSnapshot};
    use std::sync::Arc;
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "OrdinaryApplication", "Version8_2_16");
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", "");
    let modern = external(&root.join("modern-external"), "ModernProcessor", "");
    let project = project(root);
    let (host, vfs, ids) = host(&project, &[(legacy, ""), (modern, "")]);
    let context = host.raw_database().file_compilation_context(ids[0]).unwrap();
    assert_eq!(context.origin, CompilationContextOrigin::ExplicitExternalOwner);
    assert_eq!(context.compatibility_mode.as_deref(), Some("Version8_2_16"));
    assert_eq!(context.default_run_mode.as_deref(), Some("OrdinaryApplication"));
    assert!(context.environment.ordinary_app_support);
    assert!(!context.environment.managed_run_mode);
    assert_eq!(context.environment.ordinary_forms_in_managed_app, Some(false));
    assert_eq!(
        host.raw_database().metadata_symbol_roots_for_file(ids[0], bsl_metadata::MdoType::Catalog),
        Some(vec![root.join("legacy")])
    );
    assert_eq!(
        host.raw_database()
            .metadata_symbol_roots_for_file(ids[0], bsl_metadata::MdoType::ExternalDataProcessor),
        Some(vec![root.join("legacy-external")])
    );

    let header_path = root.join("legacy/Configuration.xml");
    let header = vfs.with_write(|vfs| vfs.file_id(&VfsPath::from(header_path.clone())).unwrap());
    let mut view = EditorView::new(WorkspaceSnapshot::capture(host.raw_database(), 0));
    let text = fs::read_to_string(&header_path).unwrap().replace("Version8_2_16", "Version8_3_10");
    view.open(header, header_path, Arc::from(text));
    assert_eq!(
        view.database().file_compilation_context(ids[0]).unwrap().compatibility_mode.as_deref(),
        Some("Version8_3_10")
    );
    assert_eq!(
        host.raw_database().file_compilation_context(ids[0]).unwrap().compatibility_mode.as_deref(),
        Some("Version8_2_16"),
        "the independent view must not rewrite the owner backend"
    );
    assert_eq!(
        view.database().file_compilation_context(ids[1]).unwrap().compatibility_mode.as_deref(),
        Some("Version8_3_27")
    );
    assert!(view.change(header, Arc::from("<broken>")));
    let invalid = view.database().file_compilation_context(ids[0]).unwrap();
    assert_eq!(invalid.origin, CompilationContextOrigin::Unknown);
    assert!(invalid.compatibility_mode.is_none());
    assert!(
        view.database()
            .metadata_symbol_roots_for_file(header, bsl_metadata::MdoType::Catalog)
            .is_none(),
        "an unreadable dependency header cannot prove a host metadata identity"
    );
    assert!(view
        .database()
        .metadata_symbol_roots_for_file(ids[0], bsl_metadata::MdoType::Catalog)
        .is_none());
    let extension = fs::read_to_string(root.join("legacy/Configuration.xml")).unwrap().replace(
        "</Properties>",
        "<ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>",
    );
    assert!(view.change(header, Arc::from(extension)));
    let invalid = view.database().file_compilation_context(ids[0]).unwrap();
    assert_eq!(invalid.origin, CompilationContextOrigin::Unknown);
    assert!(
        invalid.compatibility_mode.is_none(),
        "an extension header cannot establish main-configuration compatibility"
    );
}

#[test]
fn legacy_default_and_unknown_owner_keep_distinct_provenance() {
    for has_main in [true, false] {
        let temp = stdx::test_temp::tempdir().unwrap();
        let root = temp.path();
        if has_main {
            configuration(
                &root.join("modern"),
                "ModernOnly",
                "ManagedApplication",
                "Version8_3_27",
            );
        }
        let code = "Процедура Проверить()\n    Значение = НеизвестноеИмяКонфигурации;\n    Ссылка = Справочники.ОтсутствующийКаталог.ПустаяСсылка();\n    Параметр = ПараметрЗапуска;\n    ЗавершитьРаботуСистемы();\nКонецПроцедуры";
        let source = external(&root.join("external"), "Processor", code);
        let config = if has_main {
            "[source]\nroot = \"modern\"\nexternals = [{name = \"Object\", path = \"external\"}]"
        } else {
            "[source]\nexternals = [{name = \"Object\", path = \"external\"}]"
        };
        write(root, "bsl-analyzer.toml", config);
        let project = Project::new(root).unwrap();
        let (host, _, ids) = host(&project, &[(source, code)]);
        let db = host.raw_database();
        let context = db.file_compilation_context(ids[0]).unwrap();
        assert_eq!(
            context.origin,
            if has_main {
                hir::CompilationContextOrigin::LegacyExternalDefault
            } else {
                hir::CompilationContextOrigin::Unknown
            }
        );
        assert!(!context.has_proven_external_owner());
        assert!(db
            .metadata_symbol_roots_for_file(ids[0], bsl_metadata::MdoType::Catalog)
            .is_none());
        assert!(db
            .metadata_symbol_roots_for_file(ids[0], bsl_metadata::MdoType::ExternalDataProcessor)
            .is_some());
        if has_main {
            assert!(
                db.resolve_metadata_object_for_file(
                    ids[0],
                    bsl_metadata::MdoType::Catalog,
                    "ModernOnly"
                )
                .is_some(),
                "legacy type visibility is preserved"
            );
        } else {
            assert!(context.compatibility_mode.is_none());
            let diagnostics =
                host.analysis().diagnostics(ids[0], &DiagnosticsConfig::all_enabled());
            assert!(
                !diagnostics.iter().any(|d| matches!(
                    d.code,
                    DiagnosticCode::UnavailableInEnvironment
                        | DiagnosticCode::ModuleAccessibility
                        | DiagnosticCode::UnresolvedName
                        | DiagnosticCode::UnresolvedField
                        | DiagnosticCode::UnresolvedBareCall
                )),
                "unknown owner cannot prove host-dependent failure: {diagnostics:?}"
            );
        }
    }
}

fn common_module(root: &Path, export: &str) -> PathBuf {
    write(
        root,
        "CommonModules/SharedLibrary.xml",
        r#"<MetaDataObject><CommonModule uuid="00000000-0000-0000-0000-000000000005"><Properties><Name>SharedLibrary</Name><Server>true</Server><ClientManagedApplication>false</ClientManagedApplication><ServerCall>false</ServerCall></Properties></CommonModule></MetaDataObject>"#,
    );
    let path = "CommonModules/SharedLibrary/Ext/Module.bsl";
    write(root, path, &format!("Процедура {export}() Экспорт\nКонецПроцедуры"));
    root.join(path)
}

#[test]
fn selected_owner_bodies_are_prepared_without_becoming_diagnostic_targets() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "ManagedApplication", "Version8_2_16");
    let old_library = common_module(&root.join("legacy"), "LegacyExport").canonicalize().unwrap();
    let modern_library = common_module(&root.join("modern"), "ModernExport");
    let modern_library_code = fs::read_to_string(&modern_library).unwrap();
    let code = "&НаСервере\nПроцедура Проверить()\n    SharedLibrary.LegacyExport();\n    SharedLibrary.ModernExport();\nКонецПроцедуры";
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", code);
    let modern = external(&root.join("modern-external"), "ModernProcessor", code);
    let project = project(root);
    let (host, vfs, ids) =
        host(&project, &[(legacy, code), (modern, code), (modern_library, &modern_library_code)]);
    let analysis = host.analysis();
    let offset =
        (code.find("SharedLibrary.LegacyExport").unwrap() + "SharedLibrary.".len() + 2) as u32;
    let target = analysis
        .goto_definition(ids[0], offset)
        .expect("owner dependency body was prepared by the shared host");
    assert_eq!(
        target.file_id,
        vfs.with_write(|vfs| vfs.file_id(&VfsPath::from(old_library)).unwrap())
    );
    for (id, missing) in [(ids[0], "ModernExport"), (ids[1], "LegacyExport")] {
        let diagnostics = analysis.diagnostics(id, &DiagnosticsConfig::all_enabled());
        let unresolved = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .collect::<Vec<_>>();
        assert_eq!(unresolved.len(), 1, "{diagnostics:?}");
        assert!(unresolved[0].message.contains(missing), "{unresolved:?}");
    }
    let view = ide_host_core::EditorView::new(ide_host_core::WorkspaceSnapshot::capture(
        host.raw_database(),
        0,
    ));
    assert_eq!(view.analysis().goto_definition(ids[0], offset).unwrap().file_id, target.file_id);
    assert!(!project.source_roots().contains(&root.join("legacy")));
}

#[test]
fn same_owner_namesakes_and_foreign_extension_dependencies_are_rejected() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "ManagedApplication", "Version8_2_16");
    external(&root.join("first"), "Shared", "");
    external(&root.join("second"), "Shared", "");
    for owner in [", configuration_root = \"modern\"", ""] {
        write(root, "bsl-analyzer.toml", &format!("[source]\nroot = \"modern\"\nexternals = [{{name=\"First\",path=\"first\"{owner}}},{{name=\"Second\",path=\"second\"{owner}}}]"));
        assert!(
            Project::new(root).is_err(),
            "same owner or an unproved owner cannot separate namesakes"
        );
    }
    write(root, "extension/Configuration.xml", "<MetaDataObject><Configuration><Properties><Name>Extension</Name><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>");
    write(root, "bsl-analyzer.toml", "[source]\nroot=\"modern\"\nextensions=[{name=\"Extension\",path=\"extension\",dependsOn=[]}]\nexternals=[{name=\"First\",path=\"first\",configuration_root=\"legacy\",dependsOn=[\"Extension\"]}]");
    let error = Project::new(root).unwrap_err().to_string();
    assert!(error.contains("extension dependencies"), "{error}");
}

#[test]
fn external_report_main_attribute_reaches_the_report_object_export() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    write(
        root,
        "report/Shared.xml",
        r#"<MetaDataObject><ExternalReport uuid="00000000-0000-0000-0000-000000000006"><Properties><Name>Shared</Name></Properties></ExternalReport></MetaDataObject>"#,
    );
    let object_code = "Процедура ReportExport() Экспорт\nКонецПроцедуры";
    let object_path = root.join("report/Shared/Ext/ObjectModule.bsl");
    write(root, "report/Shared/Ext/ObjectModule.bsl", object_code);
    let form_code = "&НаСервере\nПроцедура Проверить()\n    Значение = РеквизитФормыВЗначение(\"Объект\");\n    Значение.ReportExport();\nКонецПроцедуры";
    let form_path = managed_form(&root.join("report"), "Shared", form_code);
    let form_xml = root.join("report/Shared/Forms/Форма/Ext/Form.xml");
    let text = fs::read_to_string(&form_xml)
        .unwrap()
        .replace("ExternalDataProcessorObject", "ExternalReportObject");
    fs::write(form_xml, text).unwrap();
    write(root, "bsl-analyzer.toml", "[source]\nroot=\"modern\"\nexternals=[{name=\"Report\",path=\"report\",configuration_root=\"modern\"}]");
    let project = Project::new(root).unwrap();
    let (host, _, ids) = host(&project, &[(object_path, object_code), (form_path, form_code)]);
    let analysis = host.analysis();
    let target = analysis
        .goto_definition(
            ids[1],
            (form_code.find("Значение.ReportExport").unwrap() + "Значение.".len() + 2) as u32,
        )
        .expect("main report attribute keeps ExternalReportObject");
    assert_eq!(target.file_id, ids[0]);
    let diagnostics = analysis.diagnostics(ids[1], &DiagnosticsConfig::all_enabled());
    assert!(
        !diagnostics.iter().any(|d| matches!(
            d.code,
            DiagnosticCode::UnresolvedMethodCall | DiagnosticCode::ModuleAccessibility
        )),
        "{diagnostics:?}"
    );
    assert_eq!(
        host.raw_database()
            .metadata_symbol_roots_for_file(ids[1], bsl_metadata::MdoType::ExternalReport),
        Some(vec![root.join("report")])
    );
    assert_eq!(
        host.raw_database()
            .metadata_symbol_roots_for_file(ids[1], bsl_metadata::MdoType::ExternalDataProcessor),
        Some(Vec::new())
    );
}

#[test]
fn main_project_overrides_do_not_become_facts_of_a_different_owner() {
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "ManagedApplication", "Version8_2_16");
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", "");
    let modern = external(&root.join("modern-external"), "ModernProcessor", "");
    let _ = project(root);
    let config_path = root.join("bsl-analyzer.toml");
    let source_config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("configuration_root = \"modern\"", "configuration_root = \"modern/.\"");
    fs::write(config_path, format!("compatibility_mode=\"Version8_3_5\"\n{source_config}\n[diagnostics]\nordinaryAppSupport=true\n[features]\nchecked_environments=[\"Сервер\"]\n")).unwrap();
    let project = Project::new(root).unwrap();
    let (host, _, ids) = host(&project, &[(legacy, ""), (modern, "")]);
    let different_owner = host.raw_database().file_compilation_context(ids[0]).unwrap();
    let main_owner = host.raw_database().file_compilation_context(ids[1]).unwrap();
    assert_eq!(different_owner.compatibility_mode.as_deref(), Some("Version8_2_16"));
    assert!(!different_owner.environment.ordinary_app_support);
    assert_eq!(main_owner.compatibility_mode.as_deref(), Some("Version8_3_5"));
    assert!(main_owner.environment.ordinary_app_support);
    assert_eq!(
        different_owner.environment.checked_environments,
        hir::execution_env::EnvFlags::SERVER
    );
    assert_eq!(main_owner.environment.checked_environments, hir::execution_env::EnvFlags::SERVER);
}

#[test]
fn dependency_body_and_header_changes_reach_existing_and_reopened_views_without_a_loop() {
    use ide_host_core::{EditorView, SourceBatchChange, WorkspaceBackend};
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("modern"), "ModernOnly", "ManagedApplication", "Version8_3_27");
    configuration(&root.join("legacy"), "LegacyOnly", "ManagedApplication", "Version8_2_16");
    let library = common_module(&root.join("legacy"), "LegacyExport");
    let code = "&НаСервере\nПроцедура Проверить()\n    SharedLibrary.LegacyExport();\n    SharedLibrary.NewExport();\nКонецПроцедуры";
    let legacy = external(&root.join("legacy-external"), "LegacyProcessor", code);
    let modern = external(&root.join("modern-external"), "ModernProcessor", "");
    let project = project(root);
    let (host, vfs, ids) = host(&project, &[(legacy, code), (modern, "")]);
    let mut backend = WorkspaceBackend::new(host);
    let mut view = EditorView::new(backend.snapshot());
    let missing = |view: &EditorView| {
        view.analysis()
            .diagnostics(ids[0], &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall)
            .map(|d| d.message)
            .collect::<Vec<_>>()
    };
    assert!(missing(&view).iter().any(|message| message.contains("NewExport")));
    fs::write(&library, "Процедура NewExport() Экспорт\nКонецПроцедуры").unwrap();
    let changed = backend
        .apply_source_batch(Vec::<SourceBatchChange>::new(), |db, _| {
            ide_host_core::refresh_metadata_substrate(db, &vfs, std::slice::from_ref(&library))
        })
        .expect("dependency body edit publishes a generation");
    assert!(view.catch_up_deltas(backend.snapshot(), &[changed]));
    let after = missing(&view);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].contains("LegacyExport"), "{after:?}");
    for _ in 0..3 {
        assert!(
            backend
                .apply_source_batch(Vec::<SourceBatchChange>::new(), |db, _| {
                    ide_host_core::refresh_metadata_substrate(
                        db,
                        &vfs,
                        std::slice::from_ref(&library),
                    )
                })
                .is_none(),
            "unchanged input does not publish or rebuild"
        );
    }
    let header = root.join("legacy/Configuration.xml");
    let text = fs::read_to_string(&header).unwrap().replace("Version8_2_16", "Version8_3_10");
    fs::write(&header, text).unwrap();
    let changed = backend
        .apply_source_batch(Vec::<SourceBatchChange>::new(), |db, _| {
            ide_host_core::refresh_metadata_substrate(db, &vfs, std::slice::from_ref(&header))
        })
        .expect("owner header edit publishes a generation");
    assert!(view.catch_up_deltas(backend.snapshot(), &[changed]));
    assert_eq!(
        view.database().file_compilation_context(ids[0]).unwrap().compatibility_mode.as_deref(),
        Some("Version8_3_10")
    );
    let reopened = EditorView::new(backend.snapshot());
    assert_eq!(missing(&view), missing(&reopened));
    assert_eq!(
        reopened.database().file_compilation_context(ids[0]).unwrap().compatibility_mode.as_deref(),
        Some("Version8_3_10")
    );
}

#[test]
fn ordinary_external_form_checks_own_object_method_guards() {
    use hir::execution_env::EnvFlags;
    let temp = stdx::test_temp::tempdir().unwrap();
    let root = temp.path();
    configuration(&root.join("base"), "Base", "OrdinaryApplication", "Version8_2_16");
    let object_code = "#Если Сервер Или ТолстыйКлиентОбычноеПриложение Тогда\nПроцедура PublicMethod() Экспорт\nКонецПроцедуры\nПроцедура PrivateMethod()\nКонецПроцедуры\n#КонецЕсли\n#Если Сервер Тогда\nПроцедура ServerOnly() Экспорт\nКонецПроцедуры\n#КонецЕсли\n#Если Не ТолстыйКлиентОбычноеПриложение Тогда\nПроцедура NotOrdinary() Экспорт\nКонецПроцедуры\n#КонецЕсли";
    let object = external(&root.join("epf"), "Probe", object_code);
    write(
        root,
        "epf/Probe/Forms/Форма.xml",
        r#"<MetaDataObject><Form><Properties><Name>Форма</Name><FormType>Ordinary</FormType></Properties></Form></MetaDataObject>"#,
    );
    write(
        root,
        "epf/Probe/Forms/Форма/Ext/Form/Form.json",
        r#"{"schema":2,"attributes":[{"name":"ОбработкаОбъект","is_main":true,"attr_type":{"Ref":{"mdo_type":"ExternalDataProcessor","name":"Probe"}}}]}"#,
    );
    let form_code = "Процедура Проверить()\n ОбработкаОбъект.PublicMethod();\n ОбработкаОбъект.PrivateMethod();\n ОбработкаОбъект.ServerOnly();\n ОбработкаОбъект.NotOrdinary();\n ЭтаФорма.ОбработкаОбъект.PublicMethod();\n ThisForm.ОбработкаОбъект.PrivateMethod();\n ЭтотОбъект.ОбработкаОбъект.NotOrdinary();\nКонецПроцедуры\nПроцедура Shadowed(ЭтаФорма, ThisObject)\n ЭтаФорма.ОбработкаОбъект.PrivateMethod();\n ThisObject.ОбработкаОбъект.NotOrdinary();\nКонецПроцедуры\nПроцедура LocalShadow()\n ЭтаФорма = Новый Структура;\n ЭтаФорма.ОбработкаОбъект.PrivateMethod();\nКонецПроцедуры\nПроцедура OtherForm()\n ДругаяФорма = ПолучитьФорму(\"Другая\");\n ДругаяФорма.ОбработкаОбъект.PrivateMethod();\nКонецПроцедуры";
    let form = root.join("epf/Probe/Forms/Форма/Ext/Form/Module.bsl");
    write(root, "epf/Probe/Forms/Форма/Ext/Form/Module.bsl", form_code);
    write(root, "bsl-analyzer.toml", "[source]\nroot=\"base\"\nexternals=[{name=\"Probe\",path=\"epf\",configurationRoot=\"base\"}]\n[features]\nchecked_environments=[\"ТолстыйКлиентОбычноеПриложение\",\"Сервер\"]\n");
    let project = Project::new(root).unwrap();
    let (host, _, ids) = host(&project, &[(object, object_code), (form, form_code)]);
    assert!(host
        .raw_database()
        .file_compilation_context(ids[1])
        .unwrap()
        .environment
        .checked_environments
        .contains(EnvFlags::THICK_CLIENT_ORDINARY));
    use hir::DefDatabase;
    let view = ide_host_core::EditorView::new(ide_host_core::WorkspaceSnapshot::capture(
        host.raw_database(),
        0,
    ));
    assert!(
        view.database().module_metadata(hir::ModuleId::new(ids[1])).is_ordinary_form_module(),
        "external ordinary form must stay readable inside prepared EditorView"
    );
    let db = host.raw_database();
    let module = hir::ModuleId::new(ids[0]);
    let method =
        db.module_interface(module).find_method(&hir::Name::new("ServerOnly")).unwrap().clone();
    let metadata = db.module_metadata(module);
    let context = db.file_compilation_context(ids[0]).unwrap();
    assert_eq!(
        context.body_environment(&metadata, &method.directives),
        EnvFlags::THICK_CLIENT_ORDINARY
    );
    assert!(method.preproc_undecided.contains(EnvFlags::THICK_CLIENT_ORDINARY));
    let caller = db.module_metadata(hir::ModuleId::new(ids[1]));
    assert!(caller.is_ordinary_form_module());
    assert!(hir::module_implicit_fields(db, ids[1])
        .iter()
        .any(|f| f.name.as_str() == "ОбработкаОбъект"));
    use hir::{HirDatabase, TypeKernelDb, TypeKind};
    let other = *db.infer(ids[1]).var_types.get("другаяформа").unwrap();
    let alternatives = match db.lookup_type(other) {
        TypeKind::Union(types) => types.to_vec(),
        _ => vec![other],
    };
    assert!(
        alternatives.iter().any(|ty| matches!(db.lookup_type(*ty), TypeKind::PlatformObject(_))),
        "other form must have a platform type"
    );
    let found = host.analysis().diagnostics(ids[1], &DiagnosticsConfig::all_enabled());
    let access =
        found.iter().filter(|d| d.code == DiagnosticCode::ModuleAccessibility).collect::<Vec<_>>();
    assert_eq!(access.len(), 2, "{found:?}");
    assert!(access[0].message.contains("NotOrdinary"));
    let unresolved =
        found.iter().filter(|d| d.code == DiagnosticCode::UnresolvedMethodCall).collect::<Vec<_>>();
    assert_eq!(unresolved.len(), 2, "{found:?}");
    assert!(unresolved[0].message.contains("PrivateMethod"));
}

#[test]
fn edt_external_data_processor_resolves_object_module_and_form_context() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();

    // EDT host configuration with a catalog referenced by the external processor.
    let base_src = root.join("host_cf/src");
    std::fs::create_dir_all(base_src.join("Configuration")).unwrap();
    std::fs::write(
        base_src.join("Configuration/Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000010">
  <name>Host</name>
  <compatibilityMode>8.3.24</compatibilityMode>
  <defaultRunMode>ManagedApplication</defaultRunMode>
  <catalogs>Catalog.Товары</catalogs>
</mdclass:Configuration>"#,
    )
    .unwrap();
    std::fs::create_dir_all(base_src.join("Catalogs/Товары")).unwrap();
    std::fs::write(
        base_src.join("Catalogs/Товары/Товары.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000011">
  <name>Товары</name>
</mdclass:Catalog>"#,
    )
    .unwrap();

    // EDT external data processor project with ObjectModule + managed Form.form.
    let epf_obj = root.join("epf_tool/src/ExternalDataProcessors/Инструмент");
    let form_dir = epf_obj.join("Forms/Форма");
    std::fs::create_dir_all(&form_dir).unwrap();
    std::fs::write(
        root.join("epf_tool/DT-INF/PROJECT.PMF")
            .parent()
            .map(|p| {
                std::fs::create_dir_all(p).unwrap();
                root.join("epf_tool/DT-INF/PROJECT.PMF")
            })
            .unwrap(),
        "Base-Project: host_cf\n",
    )
    .unwrap();
    std::fs::write(
        epf_obj.join("Инструмент.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000020">
  <name>Инструмент</name>
  <defaultForm>ExternalDataProcessor.Инструмент.Form.Форма</defaultForm>
  <attributes uuid="00000000-0000-0000-0000-000000000021">
    <name>Товар</name>
    <type>
      <types>CatalogRef.Товары</types>
    </type>
  </attributes>
  <forms uuid="00000000-0000-0000-0000-000000000022">
    <name>Форма</name>
  </forms>
</mdclass:ExternalDataProcessor>"#,
    )
    .unwrap();
    let obj_code =
        "&НаСервере\nФункция ПолучитьТовар() Экспорт\n\tВозврат ЭтотОбъект.Товар;\nКонецФункции\n";
    let obj_bsl = epf_obj.join("ObjectModule.bsl");
    std::fs::write(&obj_bsl, obj_code).unwrap();
    std::fs::write(
        form_dir.join("Form.form"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form">
  <attributes>
    <name>Объект</name>
    <id>1</id>
    <valueType>
      <types>ExternalDataProcessorObject.Инструмент</types>
    </valueType>
    <main>true</main>
  </attributes>
</form:Form>"#,
    )
    .unwrap();
    let form_code = "&НаСервере\nПроцедура Тест()\n\tТ = Объект.Товар;\n\tР = РеквизитФормыВЗначение(\"Объект\").ПолучитьТовар();\n\tСообщить(Т);\n\tСообщить(Р);\nКонецПроцедуры\n";
    let form_bsl = form_dir.join("Module.bsl");
    std::fs::write(&form_bsl, form_code).unwrap();

    let project = project_model::Project::new(root).unwrap();
    assert_eq!(project.external_paths().len(), 1);

    let (analysis_host, _, ids) = host(&project, &[(obj_bsl, obj_code), (form_bsl, form_code)]);
    use hir::DefDatabase;
    let db = analysis_host.raw_database();
    let obj_meta = db.module_metadata(hir::ModuleId::new(ids[0]));
    assert_eq!(obj_meta.module_type, bsl_metadata::ModuleType::ObjectModule);
    assert_eq!(
        obj_meta.mdo.as_ref().map(|m| (m.mdo_type, m.name.as_str())),
        Some((bsl_metadata::MdoType::ExternalDataProcessor, "Инструмент"))
    );

    let form_meta = db.module_metadata(hir::ModuleId::new(ids[1]));
    assert_eq!(form_meta.module_type, bsl_metadata::ModuleType::FormModule);
    assert!(form_meta.form.is_some(), "EDT external form must load Form.form");
    let form_diags =
        analysis_host.analysis().diagnostics(ids[1], &DiagnosticsConfig::all_enabled());
    let unresolved: Vec<_> = form_diags
        .iter()
        .filter(|d| {
            matches!(d.code, DiagnosticCode::UnresolvedField | DiagnosticCode::UnresolvedMethodCall)
        })
        .collect();
    assert!(
        unresolved.is_empty(),
        "EDT external form must resolve own attribute and ObjectModule export: {unresolved:?}"
    );

    // Lowercase Russian collection (`внешниеобработки`) + leftover Designer `Ext/ObjectModule.bsl`:
    // enrolled EDT descriptor must resolve the EDT `ObjectModule.bsl` (never the Designer leftover).
    let ru_dir = stdx::test_temp::tempdir().unwrap();
    let ru_root = ru_dir.path();
    let ru_obj = ru_root.join("src/внешниеобработки/Инструмент");
    let ru_form = ru_obj.join("Forms/Форма");
    std::fs::create_dir_all(&ru_form).unwrap();
    std::fs::write(
        ru_obj.join("Инструмент.mdo"),
        r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000020"><name>Инструмент</name><forms uuid="00000000-0000-0000-0000-000000000022"><name>Форма</name></forms></mdclass:ExternalDataProcessor>"#,
    )
    .unwrap();
    let ru_obj_bsl = ru_obj.join("ObjectModule.bsl");
    std::fs::write(&ru_obj_bsl, obj_code).unwrap();
    std::fs::write(
        ru_form.join("Form.form"),
        r#"<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form"><attributes><name>Объект</name><id>1</id><valueType><types>ExternalDataProcessorObject.Инструмент</types></valueType><main>true</main></attributes></form:Form>"#,
    )
    .unwrap();
    let ru_form_bsl = ru_form.join("Module.bsl");
    std::fs::write(&ru_form_bsl, form_code).unwrap();
    let stale_designer = ru_root.join("src/Инструмент/Ext/ObjectModule.bsl");
    std::fs::create_dir_all(stale_designer.parent().unwrap()).unwrap();
    std::fs::write(&stale_designer, "").unwrap();
    // An excluded second EDT external report alongside `Инструмент` must NOT make the
    // unbootstrapped external resolver think the root is ambiguous and fall back to Designer.
    let excluded_old = ru_root.join("src/ExternalReports/Old");
    std::fs::create_dir_all(&excluded_old).unwrap();
    std::fs::write(
        excluded_old.join("Old.mdo"),
        r#"<mdclass:ExternalReport xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Old</name></mdclass:ExternalReport>"#,
    )
    .unwrap();
    std::fs::write(
        ru_root.join("bsl-analyzer.toml"),
        "[source]\nexclude = [\"src/ExternalReports/Old\"]\n",
    )
    .unwrap();
    let ru_project = project_model::Project::new(ru_root).unwrap();
    // Unbootstrapped DB (no metadata listing, as in graph scan): must STILL resolve active
    // EDT `ObjectModule.bsl`, never leftover Designer `Ext/ObjectModule.bsl`.
    {
        let mut unboot_db = RootDatabaseImpl::new();
        unboot_db.set_workspace_configs_snapshot(ide_host_core::workspace_configs_from_project(
            &ru_project,
        ));
        let mut unboot_vfs = Vfs::default();
        let mut unboot_files = Vec::new();
        let mut unboot_ids = Vec::new();
        for (path, text) in
            [(&ru_obj_bsl, obj_code), (&ru_form_bsl, form_code), (&stale_designer, "")]
        {
            let id = unboot_vfs.alloc_file_id(VfsPath::from(path.clone()));
            unboot_ids.push(id);
            unboot_files.push((id, path.clone(), text));
        }
        let mut fs = FileSet::default();
        for (id, path, _) in &unboot_files {
            fs.insert(*id, VfsPath::from(path.clone()));
        }
        unboot_db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(fs));
        for (id, _, text) in &unboot_files {
            unboot_db.set_file_source_root(*id, BSL_SOURCE_ROOT);
            unboot_db.set_file_text(*id, text);
        }
        let unboot_resolved = unboot_db
            .resolve_mdo_module_files_for_file(
                unboot_ids[1],
                hir::MdoModuleRole::Object,
                bsl_metadata::MdoType::ExternalDataProcessor,
                "Инструмент",
            )
            .unwrap();
        assert_eq!(
            unboot_resolved.iter().next().expect("unbootstrapped EDT body resolved").file,
            unboot_ids[0],
            "unbootstrapped DB without listing must still prefer active EDT ObjectModule.bsl"
        );
    }
    let extra_col = ru_root.join("src/ExternalDataProcessors/Инструмент/ObjectModule.bsl");
    std::fs::create_dir_all(extra_col.parent().unwrap()).unwrap();
    std::fs::write(&extra_col, "").unwrap();
    #[cfg_attr(not(unix), allow(unused_mut, reason = "mutated only by the symlink case below"))]
    let (mut ru_host, _, ru_ids) = host(
        &ru_project,
        &[(ru_obj_bsl, obj_code), (ru_form_bsl, form_code), (stale_designer, ""), (extra_col, "")],
    );
    // In snapshot-only mode, retargeting the stray directory on live disk to symlink at the
    // active EDT object directory must NOT rebind the frozen FileId to the active object.
    #[cfg(unix)]
    {
        ru_host.raw_database_mut().use_prepared_metadata_inputs();
        let other = ru_root.join("src/ExternalDataProcessors/Инструмент");
        std::fs::rename(&other, ru_root.join("old_stray")).unwrap();
        std::os::unix::fs::symlink(&ru_obj, &other).unwrap();
    }
    {
        use hir::DefDatabase as _;
        assert!(
            ru_host.raw_database().module_metadata(hir::ModuleId::new(ru_ids[3])).mdo.is_none(),
            "stray ObjectModule.bsl in parallel ExternalDataProcessors/ must not bind to active внешниеобработки/ descriptor (even after live symlink retarget in prepared snapshot)"
        );
    }
    // Canonical BSL body inside a symlinked EDT external object directory
    // (`src/ExternalReports/T -> src/physical/T`) still resolves via `resolve_mdo_module_files_for_file`.
    #[cfg(unix)]
    {
        let sym_ext_dir = stdx::test_temp::tempdir().unwrap();
        let sym_r = sym_ext_dir.path().canonicalize().unwrap();
        write(
            &sym_r,
            "src/physical/T/T.mdo",
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>T</name></m:ExternalReport>"#,
        );
        write(&sym_r, "src/physical/T/ObjectModule.bsl", "");
        std::fs::create_dir_all(sym_r.join("src/ExternalReports")).unwrap();
        std::os::unix::fs::symlink(
            sym_r.join("src/physical/T"),
            sym_r.join("src/ExternalReports/T"),
        )
        .unwrap();
        let (sym_h, _, sym_ids) = host(
            &Project::new(&sym_r).unwrap(),
            &[(sym_r.join("src/physical/T/ObjectModule.bsl"), "")],
        );
        let sym_bodies = sym_h
            .raw_database()
            .resolve_mdo_module_files_for_file(
                sym_ids[0],
                hir::MdoModuleRole::Object,
                bsl_metadata::MdoType::ExternalReport,
                "T",
            )
            .unwrap();
        assert_eq!(
            sym_bodies.iter().next().map(|b| b.file),
            Some(sym_ids[0]),
            "canonical ObjectModule.bsl under symlinked EDT external dir must resolve"
        );
    }
    let resolved_bodies = ru_host
        .raw_database()
        .resolve_mdo_module_files_for_file(
            ru_ids[1],
            hir::MdoModuleRole::Object,
            bsl_metadata::MdoType::ExternalDataProcessor,
            "Инструмент",
        )
        .unwrap();
    let resolved_file = resolved_bodies.iter().next().expect("EDT body resolved").file;
    assert_eq!(
        resolved_file, ru_ids[0],
        "active EDT .mdo root must resolve its own ObjectModule.bsl, never leftover Designer Ext/ObjectModule.bsl"
    );

    // EDT external object literally named `Ext` (`ExternalDataProcessors/Ext/Ext.mdo` +
    // `ExternalDataProcessors/Ext/ObjectModule.bsl`) resolves its own `Ext` metadata object
    // rather than misreading `Ext` as the Designer service directory.
    let ext_dir = stdx::test_temp::tempdir().unwrap();
    let ext_root = ext_dir.path();
    let ext_obj = ext_root.join("src/ExternalDataProcessors/Ext");
    std::fs::create_dir_all(&ext_obj).unwrap();
    std::fs::write(
        ext_obj.join("Ext.mdo"),
        r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000030"><name>Ext</name></mdclass:ExternalDataProcessor>"#,
    )
    .unwrap();
    let ext_obj_bsl = ext_obj.join("ObjectModule.bsl");
    std::fs::write(&ext_obj_bsl, obj_code).unwrap();
    let ext_project = project_model::Project::new(ext_root).unwrap();
    let (ext_host, _, ext_ids) = host(&ext_project, &[(ext_obj_bsl, obj_code)]);
    let ext_meta = ext_host.raw_database().module_metadata(hir::ModuleId::new(ext_ids[0]));
    assert_eq!(
        ext_meta.mdo.as_ref().map(|m| (m.mdo_type, m.name.as_str())),
        Some((bsl_metadata::MdoType::ExternalDataProcessor, "Ext")),
        "EDT external object literally named Ext must attach its own metadata object"
    );
}

#[test]
fn edt_protected_common_module_updates_when_body_becomes_readable() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("Configuration")).unwrap();
    std::fs::write(
        root.join("Configuration/Configuration.mdo"),
        r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name></mdclass:Configuration>"#,
    )
    .unwrap();
    let cm_dir = root.join("CommonModules/Секрет");
    std::fs::create_dir_all(&cm_dir).unwrap();
    std::fs::write(
        cm_dir.join("Секрет.mdo"),
        r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
    )
    .unwrap();
    let body_path = cm_dir.join("Module.bsl");
    let mut payload = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
    payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
    std::fs::write(&body_path, &payload).unwrap();

    let project = project_model::Project::new(root).unwrap();
    let vfs = TestVfs(RefCell::new(Vfs::default()));
    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(VfsPath::from(body_path.clone())));

    let mut db = RootDatabaseImpl::new();
    db.set_workspace_configs_snapshot(ide_host_core::workspace_configs_from_project(&project));
    db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(FileSet::default()));
    ide_host_core::register_files_disk_backed(
        &mut db,
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );

    use bsl_metadata::traits::Module;
    assert!(db.configuration_for_root(root).find_common_module("Секрет").unwrap().is_protected());

    let mut host_inst = AnalysisHost::from_database(db);
    host_inst.bootstrap_metadata_substrate(&vfs);
    // Opening a readable overlay in EditorView over a ProtectedBinary module must restore
    // reverse lookup (`common_module_for_file_id`) without rebuilding the listing.
    {
        let mut editor_view = ide_host_core::EditorView::new(
            ide_host_core::WorkspaceSnapshot::capture(host_inst.raw_database(), 1),
        );
        editor_view.open(
            file_id,
            body_path.clone(),
            std::sync::Arc::from("Процедура П() Экспорт\nКонецПроцедуры"),
        );
        assert!(!editor_view.database().file_is_unread(file_id));
        assert!(
            editor_view.database().common_module_for_file_id(file_id).is_some(),
            "EditorView::open over ProtectedBinary must resolve common_module_for_file_id"
        );
    }
    // Designer fixture with `Ext/Module.bin` (no `.bsl` body) must keep `is_protected() == true`
    // in `configuration_for_root` even after `bootstrap_metadata_substrate`.
    {
        let designer_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bsl-metadata/fixtures/designer")
            .canonicalize()
            .unwrap();
        let des_proj = project_model::Project::new(&designer_fixture).unwrap();
        let (des_host, _, _) = host(&des_proj, &[]);
        assert!(
            des_host
                .raw_database()
                .configuration_for_root(&designer_fixture)
                .find_common_module("ЗащищенныйМодуль")
                .unwrap()
                .is_protected(),
            "Designer CommonModule protected via Ext/Module.bin must keep is_protected() after bootstrap"
        );
    }
    // Non-prepared DB (`!metadata_snapshot_only`): disk-loaded `configuration_for_root`
    // must ALSO invalidate when a protected EDT CommonModule body becomes readable and back.
    assert!(!ide_db::RootDatabase::metadata_snapshot_only(host_inst.raw_database()));
    assert!(host_inst
        .raw_database()
        .configuration_for_root(root)
        .find_common_module("Секрет")
        .unwrap()
        .is_protected());
    std::fs::write(&body_path, "").unwrap();
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );
    host_inst.refresh_metadata_substrate(&vfs, std::slice::from_ref(&body_path));
    assert!(
        !host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "non-prepared disk config cache must invalidate when protected body becomes readable"
    );
    std::fs::write(&body_path, &payload).unwrap();
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );
    host_inst.refresh_metadata_substrate(&vfs, std::slice::from_ref(&body_path));

    host_inst.raw_database_mut().use_prepared_metadata_inputs();
    assert!(ide_db::RootDatabase::metadata_snapshot_only(host_inst.raw_database()));
    assert!(
        host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "prepared database must report protected EDT CommonModule on first read"
    );
    assert!(
        host_inst
            .raw_database()
            .resolve_common_module_for_file(file_id, "Секрет")
            .unwrap()
            .is_protected(),
        "per-module resolve_common_module_for_file must agree with configuration_for_root"
    );

    // Protected -> non-V8 unreadable (`0xFF`): must NOT read live disk before re-registration,
    // and must clear `is_protected()` once re-registered.
    std::fs::write(&body_path, [0xff]).unwrap();
    assert!(
        host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "cached prepared query must not bypass Salsa inputs to read live disk"
    );
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );
    assert!(
        !host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "replacing V8 container with corrupt unreadable bytes must clear is_protected()"
    );

    // Non-V8 unreadable -> protected -> open UTF-8 text.
    std::fs::write(&body_path, &payload).unwrap();
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );
    assert!(host_inst
        .raw_database()
        .configuration_for_root(root)
        .find_common_module("Секрет")
        .unwrap()
        .is_protected());

    std::fs::write(&body_path, "Процедура Тест()\nКонецПроцедуры\n").unwrap();
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path.clone())],
    );
    assert!(
        !host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "replacing protected binary Module.bsl with open text must clear is_protected()"
    );

    // Re-bootstrap while readable (`module_file = Some`, `unread_module_file = None`), then
    // transition readable -> protected binary: prepared inputs and body resolution must both
    // reflect the protection immediately.
    host_inst.bootstrap_metadata_substrate(&vfs);
    assert!(!host_inst
        .raw_database()
        .configuration_for_root(root)
        .find_common_module("Секрет")
        .unwrap()
        .is_protected());
    std::fs::write(&body_path, &payload).unwrap();
    ide_host_core::register_files_disk_backed(
        host_inst.raw_database_mut(),
        BSL_SOURCE_ROOT,
        &[(file_id, body_path)],
    );
    assert!(
        host_inst
            .raw_database()
            .configuration_for_root(root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "transitioning readable CommonModule to V8 binary after bootstrap must set is_protected()"
    );
    let resolved = host_inst.raw_database().resolve_common_module_files_for_file(file_id, "Секрет");
    assert!(
        resolved.iter().all(|body| body.unread),
        "common module body resolution must mark transitioned protected body unread"
    );
    assert!(
        host_inst
            .raw_database()
            .resolve_common_module_for_file(file_id, "Секрет")
            .unwrap()
            .is_protected(),
        "per-module resolve_common_module_for_file must reflect readable -> protected transition"
    );

    // Owner configuration configured separately via `configuration_root = "legacy"` must
    // also preserve EDT CommonModule protection in prepared inputs (`owner_sources::prepare`).
    let own_dir = stdx::test_temp::tempdir().unwrap();
    let own_root = own_dir.path();
    configuration(&own_root.join("modern"), "Modern", "ManagedApplication", "Version8_3_24");
    let legacy_root = own_root.join("legacy");
    std::fs::create_dir_all(legacy_root.join("Configuration")).unwrap();
    std::fs::write(
        legacy_root.join("Configuration/Configuration.mdo"),
        r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Legacy</name></mdclass:Configuration>"#,
    )
    .unwrap();
    let legacy_cm = legacy_root.join("CommonModules/Секрет");
    std::fs::create_dir_all(&legacy_cm).unwrap();
    std::fs::write(
        legacy_cm.join("Секрет.mdo"),
        r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
    )
    .unwrap();
    std::fs::write(legacy_cm.join("Module.bsl"), &payload).unwrap();
    let ext_obj_path = external(&own_root.join("E"), "Tool", "");
    std::fs::write(
        own_root.join("bsl-analyzer.toml"),
        "[source]\nroot = \"modern\"\nexternals = [{ name = \"E\", path = \"E\", configuration_root = \"legacy\" }]\n",
    )
    .unwrap();
    let own_project = project_model::Project::new(own_root).unwrap();
    let (mut own_host, _, _) = host(&own_project, &[(ext_obj_path, "")]);
    own_host.raw_database_mut().use_prepared_metadata_inputs();
    assert!(
        own_host
            .raw_database()
            .configuration_for_root(&legacy_root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected(),
        "separately attached owner configuration must preserve EDT CommonModule protection"
    );

    // Batch-registering two protected CommonModule bodies in one `apply_source_batch`
    // bumps the owning configuration revision once (deduplicated), not once per body.
    let batch_db_root = std::path::Path::new("/p");
    let mut batch_db = RootDatabaseImpl::new();
    batch_db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(FileSet::default()));
    let rev_before = batch_db.config_root_revision_for_path(batch_db_root);
    ide_host_core::apply_source_batch(
        &mut batch_db,
        BSL_SOURCE_ROOT,
        [
            ide_host_core::SourceBatchChange::Upsert {
                file_id: FileId(10),
                path: VfsPath::from(batch_db_root.join("CommonModules/A/Module.bsl")),
                source: Some(ide_host_core::BatchTextSource::ProtectedBinary),
            },
            ide_host_core::SourceBatchChange::Upsert {
                file_id: FileId(11),
                path: VfsPath::from(batch_db_root.join("CommonModules/B/Module.bsl")),
                source: Some(ide_host_core::BatchTextSource::ProtectedBinary),
            },
        ],
    );
    assert_eq!(
        batch_db.config_root_revision_for_path(batch_db_root),
        rev_before + 1,
        "batching protected CommonModule updates must deduplicate config bumps per root"
    );

    // Classification must use the exact bytes read from `canonical`, never re-open `walked`.
    #[cfg(unix)]
    {
        let sym_dir = stdx::test_temp::tempdir().unwrap();
        let file_a = sym_dir.path().join("A.bsl");
        let file_b = sym_dir.path().join("B.bsl");
        std::fs::write(&file_a, [0xff]).unwrap();
        std::fs::write(&file_b, &payload).unwrap();
        let alias = sym_dir.path().join("Module.bsl");
        std::os::unix::fs::symlink(&file_a, &alias).unwrap();
        let canonical_a = alias.canonicalize().unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&file_b, &alias).unwrap();
        let mut sym_db = RootDatabaseImpl::new();
        sym_db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(FileSet::default()));
        ide_host_core::register_files_disk_backed_aliased(
            &mut sym_db,
            BSL_SOURCE_ROOT,
            &[(FileId(0), canonical_a.clone())],
            &std::collections::HashMap::from([(canonical_a, alias)]),
        );
        assert!(
            !sym_db.file_is_protected(FileId(0)),
            "protected classification must inspect canonical bytes read, never re-open walked alias"
        );

        // Symlinked CommonModule body (`CommonModules/Секрет/Module.bsl -> root/Body.bsl`)
        // must also invalidate non-prepared disk config cache when `Body.bsl` becomes readable.
        let sl_dir = stdx::test_temp::tempdir().unwrap();
        let sl_root = sl_dir.path();
        std::fs::create_dir_all(sl_root.join("Configuration")).unwrap();
        std::fs::write(
            sl_root.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name></mdclass:Configuration>"#,
        )
        .unwrap();
        let sl_cm = sl_root.join("CommonModules/Секрет");
        std::fs::create_dir_all(&sl_cm).unwrap();
        std::fs::write(
            sl_cm.join("Секрет.mdo"),
            r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
        )
        .unwrap();
        let real_body = sl_root.join("Body.bsl");
        std::fs::write(&real_body, &payload).unwrap();
        let link_body = sl_cm.join("Module.bsl");
        std::os::unix::fs::symlink(&real_body, &link_body).unwrap();
        let canon_body = link_body.canonicalize().unwrap();
        let sl_proj = project_model::Project::new(sl_root).unwrap();
        let sl_vfs = TestVfs(RefCell::new(Vfs::default()));
        let sl_fid = sl_vfs.with_write(|vfs| vfs.alloc_file_id(VfsPath::from(canon_body.clone())));
        let mut sl_db = RootDatabaseImpl::new();
        sl_db.set_workspace_configs_snapshot(ide_host_core::workspace_configs_from_project(
            &sl_proj,
        ));
        sl_db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(FileSet::default()));
        ide_host_core::register_files_disk_backed(
            &mut sl_db,
            BSL_SOURCE_ROOT,
            &[(sl_fid, canon_body.clone())],
        );
        let mut sl_host = AnalysisHost::from_database(sl_db);
        sl_host.bootstrap_metadata_substrate(&sl_vfs);
        assert!(sl_host
            .raw_database()
            .configuration_for_root(sl_root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected());
        // Applying a readable overlay over a canonicalized symlink body must restore the
        // logical CommonModule URI (`CommonModules/Секрет/Module.bsl`), not `Body.bsl`.
        ide_host_core::apply_source_batch(
            sl_host.raw_database_mut(),
            BSL_SOURCE_ROOT,
            [ide_host_core::SourceBatchChange::Upsert {
                file_id: sl_fid,
                path: VfsPath::from(canon_body.clone()),
                source: Some(ide_host_core::BatchTextSource::Overlay(std::sync::Arc::from(
                    "// open\n",
                ))),
            }],
        );
        {
            let cfg_ov = sl_host.raw_database().configuration_for_root(sl_root);
            assert_eq!(
                cfg_ov.find_common_module("Секрет").unwrap().uri(),
                Some("CommonModules/Секрет/Module.bsl"),
                "overlay over symlinked CommonModule body must restore logical URI"
            );
            assert!(
                cfg_ov.find_module_by_uri("CommonModules/Секрет/Module.bsl").is_some(),
                "overlay over symlinked CommonModule body must restore find_module_by_uri"
            );
        }
        // Restore ProtectedBinary before disk-write check.
        ide_host_core::apply_source_batch(
            sl_host.raw_database_mut(),
            BSL_SOURCE_ROOT,
            [ide_host_core::SourceBatchChange::Upsert {
                file_id: sl_fid,
                path: VfsPath::from(canon_body.clone()),
                source: Some(ide_host_core::BatchTextSource::ProtectedBinary),
            }],
        );
        std::fs::write(&canon_body, "").unwrap();
        ide_host_core::register_files_disk_backed(
            sl_host.raw_database_mut(),
            BSL_SOURCE_ROOT,
            &[(sl_fid, canon_body)],
        );
        assert!(
            !sl_host
                .raw_database()
                .configuration_for_root(sl_root)
                .find_common_module("Секрет")
                .unwrap()
                .is_protected(),
            "canonicalized symlink CommonModule body must invalidate disk config cache on protection flip"
        );

        // Cross-root symlink (`sl_root2/CommonModules/Секрет/Module.bsl -> outside_dir/Body.bsl`)
        // whose canonical target lies outside every registered config root must still invalidate
        // non-prepared disk config cache when protection flips.
        let out_dir = stdx::test_temp::tempdir().unwrap();
        let sl2_dir = stdx::test_temp::tempdir().unwrap();
        let sl2_root = sl2_dir.path();
        std::fs::create_dir_all(sl2_root.join("Configuration")).unwrap();
        std::fs::write(
            sl2_root.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name></mdclass:Configuration>"#,
        )
        .unwrap();
        let sl2_cm = sl2_root.join("CommonModules/Секрет");
        std::fs::create_dir_all(&sl2_cm).unwrap();
        std::fs::write(
            sl2_cm.join("Секрет.mdo"),
            r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
        )
        .unwrap();
        let out_body = out_dir.path().join("Body.bsl");
        std::fs::write(&out_body, &payload).unwrap();
        let link_out = sl2_cm.join("Module.bsl");
        std::os::unix::fs::symlink(&out_body, &link_out).unwrap();
        let canon_out = link_out.canonicalize().unwrap();
        let sl2_proj = project_model::Project::new(sl2_root).unwrap();
        let sl2_vfs = TestVfs(RefCell::new(Vfs::default()));
        let sl2_fid = sl2_vfs.with_write(|vfs| vfs.alloc_file_id(VfsPath::from(canon_out.clone())));
        let mut sl2_db = RootDatabaseImpl::new();
        // Register BOTH `sl2_root` and `out_dir` as config roots (simulating a cross-root
        // symlink whose canonical target lies inside another registered root).
        let _ = sl2_proj;
        sl2_db.set_all_config_paths(
            vec![(None, sl2_root.to_path_buf()), (Some("B".into()), out_dir.path().to_path_buf())],
            None,
        );
        sl2_db.set_source_root(BSL_SOURCE_ROOT, SourceRoot::new_local(FileSet::default()));
        ide_host_core::register_files_disk_backed(
            &mut sl2_db,
            BSL_SOURCE_ROOT,
            &[(sl2_fid, canon_out.clone())],
        );
        let mut sl2_host = AnalysisHost::from_database(sl2_db);
        sl2_host.bootstrap_metadata_substrate(&sl2_vfs);
        assert!(sl2_host
            .raw_database()
            .configuration_for_root(sl2_root)
            .find_common_module("Секрет")
            .unwrap()
            .is_protected());
        std::fs::write(&canon_out, "").unwrap();
        ide_host_core::register_files_disk_backed(
            sl2_host.raw_database_mut(),
            BSL_SOURCE_ROOT,
            &[(sl2_fid, canon_out)],
        );
        assert!(
            !sl2_host
                .raw_database()
                .configuration_for_root(sl2_root)
                .find_common_module("Секрет")
                .unwrap()
                .is_protected(),
            "cross-root symlink CommonModule body must invalidate config cache on protection flip"
        );
    }
}

#[test]
fn prepared_edt_manager_module_diagnostic_ignores_unpublished_disk_configuration_xml() {
    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("Configuration")).unwrap();
    std::fs::create_dir_all(root.join("Catalogs/Заказ/Ext")).unwrap();
    std::fs::create_dir_all(root.join("CommonModules/Проба")).unwrap();
    std::fs::write(
        root.join("Configuration/Configuration.mdo"),
        r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000010"><name>Тест</name><catalogs>Catalog.Заказ</catalogs><commonModules>CommonModule.Проба</commonModules></mdclass:Configuration>"#,
    )
    .unwrap();
    std::fs::write(
        root.join("Catalogs/Заказ/Заказ.mdo"),
        r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000011"><name>Заказ</name></mdclass:Catalog>"#,
    )
    .unwrap();
    std::fs::write(
        root.join("CommonModules/Проба/Проба.mdo"),
        r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000012"><name>Проба</name><server>true</server></mdclass:CommonModule>"#,
    )
    .unwrap();
    let edt_mgr = root.join("Catalogs/Заказ/ManagerModule.bsl");
    let designer_mgr = root.join("Catalogs/Заказ/Ext/ManagerModule.bsl");
    let caller = root.join("CommonModules/Проба/Module.bsl");
    let edt_mgr_code = "Процедура Проверить(А) Экспорт\nКонецПроцедуры\n";
    let designer_mgr_code = "Процедура Проверить(А, Б) Экспорт\nКонецПроцедуры\n";
    let caller_code = "Процедура Тест() Экспорт\n    Справочники.Заказ.Проверить(1);\n    Справочники.заказ.Проверить();\nКонецПроцедуры\n";
    std::fs::write(&edt_mgr, edt_mgr_code).unwrap();
    std::fs::write(&designer_mgr, designer_mgr_code).unwrap();
    std::fs::write(&caller, caller_code).unwrap();

    let project = project_model::Project::new(root).unwrap();
    let (mut analysis_host, _, ids) = host(
        &project,
        &[(edt_mgr, edt_mgr_code), (designer_mgr, designer_mgr_code), (caller, caller_code)],
    );
    analysis_host.raw_database_mut().use_prepared_metadata_inputs();

    // Write an unpublished `Configuration.xml` onto live disk without refreshing the snapshot:
    // diagnostics over the prepared EDT snapshot must keep using the EDT manager module.
    std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
    let messages: Vec<_> = analysis_host
        .analysis()
        .diagnostics(ids[2], &DiagnosticsConfig::all_enabled())
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::MissedRequiredParameter)
        .map(|d| d.message)
        .collect();
    assert_eq!(
        messages,
        vec!["Укажите обязательный параметр 'А'".to_string()],
        "prepared EDT snapshot must not switch manager format from live disk Configuration.xml"
    );

    // Prepared snapshot with NO configuration header in METADATA_SOURCE_ROOT (but an
    // enrolled Catalog declaration `Catalogs/Заказ.xml`) must never probe live disk for
    // a newly created `Configuration/Configuration.mdo`.
    let anon_dir = stdx::test_temp::tempdir().unwrap();
    let anon_root = anon_dir.path();
    std::fs::create_dir_all(anon_root.join("Catalogs/Заказ/Ext")).unwrap();
    std::fs::create_dir_all(anon_root.join("CommonModules/Проба/Ext")).unwrap();
    std::fs::write(
        anon_root.join("Catalogs/Заказ.xml"),
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><Catalog uuid="00000000-0000-0000-0000-000000000021"><Properties><Name>Заказ</Name></Properties></Catalog></MetaDataObject>"#,
    )
    .unwrap();
    let anon_des_mgr = anon_root.join("Catalogs/Заказ/Ext/ManagerModule.bsl");
    let anon_edt_mgr = anon_root.join("Catalogs/Заказ/ManagerModule.bsl");
    let anon_caller = anon_root.join("CommonModules/Проба/Ext/Module.bsl");
    let des_one_arg = "Процедура Проверить(А) Экспорт\nКонецПроцедуры\n";
    let edt_two_args = "Процедура Проверить(А, Б) Экспорт\nКонецПроцедуры\n";
    let call_check = "Процедура Тест() Экспорт\n    Справочники.Заказ.Проверить(1);\n    Справочники.Заказ.Проверить();\nКонецПроцедуры\n";
    std::fs::write(&anon_des_mgr, des_one_arg).unwrap();
    std::fs::write(&anon_edt_mgr, edt_two_args).unwrap();
    std::fs::write(&anon_caller, call_check).unwrap();
    let anon_proj = project_model::Project::new(anon_root).unwrap();
    let (mut anon_host, _, anon_ids) = host(
        &anon_proj,
        &[(anon_des_mgr, des_one_arg), (anon_edt_mgr, edt_two_args), (anon_caller, call_check)],
    );
    anon_host.raw_database_mut().use_prepared_metadata_inputs();
    assert_eq!(
        ide_db::RootDatabase::metadata_object_roots_from_inputs(
            anon_host.raw_database(),
            anon_ids[2],
            bsl_metadata::MdoType::Catalog,
            "Заказ",
        ),
        Some(vec![anon_root.to_path_buf()])
    );
    std::fs::create_dir_all(anon_root.join("Configuration")).unwrap();
    std::fs::write(
        anon_root.join("Configuration/Configuration.mdo"),
        r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Live</name></mdclass:Configuration>"#,
    )
    .unwrap();
    let anon_msgs: Vec<_> = anon_host
        .analysis()
        .diagnostics(anon_ids[2], &DiagnosticsConfig::all_enabled())
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::MissedRequiredParameter)
        .map(|d| d.message)
        .collect();
    assert_eq!(
        anon_msgs,
        vec!["Укажите обязательный параметр 'А'".to_string()],
        "prepared headerless snapshot must keep Designer 1-arg manager and not switch to live disk Configuration.mdo 2-arg EDT manager"
    );

    // Stray `ExternalReports/Tool/ObjectModule.bsl` inside an active Designer
    // `ExternalDataProcessor` root (`Tool.xml`) must NOT bind to `ExternalDataProcessor.Tool`.
    {
        use hir::DefDatabase as _;
        let stray_dir = stdx::test_temp::tempdir().unwrap();
        let stray_r = stray_dir.path();
        let e = stray_r.join("epf/P");
        let good = external(&e, "Tool", "");
        let stray = e.join("ExternalReports/Tool/ObjectModule.bsl");
        write(&e, "ExternalReports/Tool/ObjectModule.bsl", "");
        let p = Project::new(stray_r).unwrap();
        let (h, _, stray_ids) = host(&p, &[(good, ""), (stray, "")]);
        assert!(
            h.raw_database().module_metadata(hir::ModuleId::new(stray_ids[1])).mdo.is_none(),
            "stray ExternalReports/Tool/ObjectModule.bsl must not bind to active Designer ExternalDataProcessor.Tool"
        );
    }
}
