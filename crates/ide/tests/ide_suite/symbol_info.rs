use ide::{
    is_well_formed_symbol, symbol_info, SymbolInfoRequest, SymbolInfoSections, SymbolPosition,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::metadata::{MdoEntry, MetadataListingData, WorkspaceConfigsSnapshot};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use test_fixture::Fixture;
use vfs::{FileId, FileSet, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

const CATALOG_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Catalogs/Справочник1.xml"
));

const CFE_CATALOG_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/cfe_dependencies/base/Catalogs/Товары.xml"
));

const DATA_PROCESSOR_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/DataProcessors/ТестоваяОбработка.xml"
));

const REGISTER_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/InformationRegisters/РегистрСведений1.xml"
));

const DOCUMENT_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Documents/Документ1.xml"
));

const DOCUMENT_FORM_MODULE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl"
));

const DOCUMENT_FORM_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Documents/Документ1/Forms/ФормаДокумента/Ext/Form.xml"
));

const COMMON_FORM_MODULE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/CommonForms/ТестоваяФорма/Ext/Form/Module.bsl"
));

const DATA_PROCESSOR_FORM_MODULE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/DataProcessors/ТестоваяОбработка/Forms/Форма/Ext/Form/Module.bsl"
));

const REPORT_XML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Reports/ТестовыйОтчёт.xml"
));

const REPORT_FORM_MODULE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bsl-metadata/fixtures/designer/Reports/ТестовыйОтчёт/Forms/Форма/Ext/Form/Module.bsl"
));

fn empty_listing_data() -> MetadataListingData {
    MetadataListingData {
        common_attributes: Vec::new(),
        document_journals: Vec::new(),
        document_journals_incomplete: false,
        entries: Vec::new(),
        defined_types: Vec::new(),
        common_modules: Vec::new(),
        event_subscriptions: Vec::new(),
        scheduled_jobs: Vec::new(),
        roles: Vec::new(),
        http_services: Vec::new(),
        web_services: Vec::new(),
        integration_services: Vec::new(),
        subsystems: Vec::new(),
    }
}

/// A db carrying only BSL modules, with the module index built from file paths (no metadata
/// substrate). Enough for common-module and positional resolution.
fn setup_bsl(fixture_text: &str) -> (RootDatabaseImpl, FileId) {
    let fixture = Fixture::parse(fixture_text);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::default();
    for (file_id, file) in &fixture.files {
        file_set.insert(*file_id, file.path.clone());
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for (file_id, file) in &fixture.files {
        db.set_file_source_root(*file_id, SourceRootId(0));
        db.set_file_text(*file_id, &file.content);
    }
    let test_file = fixture
        .files
        .iter()
        .find(|(_, f)| f.path.as_path().to_string_lossy().ends_with("/test.bsl"))
        .map(|(id, _)| *id)
        .unwrap_or_else(|| *fixture.files.keys().next().expect("fixture has a file"));
    (db, test_file)
}

/// A db with the `Справочник.Справочник1` catalog wired into the metadata substrate the way
/// the resident host does (config path + a listing entry mapping the object to its XML).
fn setup_catalog() -> RootDatabaseImpl {
    let mut db = RootDatabaseImpl::new();
    let bsl = FileId(0);
    let xml = FileId(1);
    let data_processor_xml = FileId(2);
    let catalog_object_module = FileId(3);
    let catalog_manager_module = FileId(4);
    let designer = designer_fixture_path();
    let mut file_set = FileSet::new();
    file_set.insert(bsl, VfsPath::new("/test.bsl"));
    file_set.insert(xml, VfsPath::from(designer.join("Catalogs/Справочник1.xml")));
    file_set.insert(
        data_processor_xml,
        VfsPath::from(designer.join("DataProcessors/ТестоваяОбработка.xml")),
    );
    file_set.insert(
        catalog_object_module,
        VfsPath::from(designer.join("Catalogs/Справочник1/Ext/ObjectModule.bsl")),
    );
    file_set.insert(
        catalog_manager_module,
        VfsPath::from(designer.join("Catalogs/Справочник1/Ext/ManagerModule.bsl")),
    );
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(bsl, SourceRootId(0));
    db.set_file_source_root(xml, SourceRootId(0));
    db.set_file_source_root(data_processor_xml, SourceRootId(0));
    db.set_file_source_root(catalog_object_module, SourceRootId(0));
    db.set_file_source_root(catalog_manager_module, SourceRootId(0));
    db.set_file_text(bsl, "Процедура Тест()\nКонецПроцедуры\n");
    db.set_file_text(xml, CATALOG_XML);
    db.set_file_text(data_processor_xml, DATA_PROCESSOR_XML);
    db.set_file_text(
        catalog_object_module,
        "Перем ЭкспортнаяПеременная Экспорт, ТолькоОбъект Экспорт;\n\
         Функция ЭкспортныйМетод(Параметр) Экспорт\n\
             Возврат Параметр;\n\
         КонецФункции\n",
    );
    db.set_file_text(
        catalog_manager_module,
        "Перем ЭкспортнаяПеременнаяМенеджера Экспорт;\n\
         Функция ЭкспортныйМетодМенеджера() Экспорт\n\
             Возврат Истина;\n\
         КонецФункции\n",
    );
    db.set_all_config_paths(vec![(None, designer.clone())], None);
    db.set_metadata_listing(
        &designer.to_string_lossy(),
        MetadataListingData {
            entries: vec![
                MdoEntry {
                    kind: bsl_metadata::MdoType::Catalog,
                    name: "Справочник1".to_string(),
                    main: xml,
                    predefined: None,
                },
                MdoEntry {
                    kind: bsl_metadata::MdoType::DataProcessor,
                    name: "ТестоваяОбработка".to_string(),
                    main: data_processor_xml,
                    predefined: None,
                },
            ],
            ..empty_listing_data()
        },
    );
    db
}

/// A db with `РегистрСведений.РегистрСведений1` wired into the metadata substrate, mirroring
/// how the resident host lists a register object.
fn setup_register() -> RootDatabaseImpl {
    let mut db = RootDatabaseImpl::new();
    let bsl = FileId(0);
    let xml = FileId(1);
    let designer = designer_fixture_path();
    let mut file_set = FileSet::new();
    file_set.insert(bsl, VfsPath::new("/test.bsl"));
    file_set.insert(xml, VfsPath::from(designer.join("InformationRegisters/РегистрСведений1.xml")));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(bsl, SourceRootId(0));
    db.set_file_source_root(xml, SourceRootId(0));
    db.set_file_text(bsl, "Процедура Тест()\nКонецПроцедуры\n");
    db.set_file_text(xml, REGISTER_XML);
    db.set_all_config_paths(vec![(None, designer.clone())], None);
    db.set_metadata_listing(
        &designer.to_string_lossy(),
        MetadataListingData {
            entries: vec![MdoEntry {
                kind: bsl_metadata::MdoType::InformationRegister,
                name: "РегистрСведений1".to_string(),
                main: xml,
                predefined: None,
            }],
            ..empty_listing_data()
        },
    );
    db
}

fn setup_forms() -> RootDatabaseImpl {
    setup_forms_with_extension(None)
}

fn setup_forms_with_extension(extension_module: Option<&str>) -> RootDatabaseImpl {
    let mut db = RootDatabaseImpl::new();
    let document_form = FileId(0);
    let common_form = FileId(1);
    let document_xml = FileId(2);
    let data_processor_form = FileId(3);
    let report_form = FileId(4);
    let data_processor_xml = FileId(5);
    let report_xml = FileId(6);
    let extension_form = FileId(7);
    let designer = designer_fixture_path();
    let extension = PathBuf::from("/extension");
    let document_form_path =
        designer.join("Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl");
    let common_form_path = designer.join("CommonForms/ТестоваяФорма/Ext/Form/Module.bsl");
    let document_xml_path = designer.join("Documents/Документ1.xml");
    let data_processor_form_path =
        designer.join("DataProcessors/ТестоваяОбработка/Forms/Форма/Ext/Form/Module.bsl");
    let report_form_path = designer.join("Reports/ТестовыйОтчёт/Forms/Форма/Ext/Form/Module.bsl");
    let data_processor_xml_path = designer.join("DataProcessors/ТестоваяОбработка.xml");
    let report_xml_path = designer.join("Reports/ТестовыйОтчёт.xml");
    let mut file_set = FileSet::new();
    file_set.insert(document_form, VfsPath::from(document_form_path));
    file_set.insert(common_form, VfsPath::from(common_form_path));
    file_set.insert(document_xml, VfsPath::from(document_xml_path));
    file_set.insert(data_processor_form, VfsPath::from(data_processor_form_path));
    file_set.insert(report_form, VfsPath::from(report_form_path));
    file_set.insert(data_processor_xml, VfsPath::from(data_processor_xml_path));
    file_set.insert(report_xml, VfsPath::from(report_xml_path));
    if extension_module.is_some() {
        file_set.insert(
            extension_form,
            VfsPath::from(
                extension.join("Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl"),
            ),
        );
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(document_form, SourceRootId(0));
    db.set_file_source_root(common_form, SourceRootId(0));
    db.set_file_source_root(document_xml, SourceRootId(0));
    db.set_file_source_root(data_processor_form, SourceRootId(0));
    db.set_file_source_root(report_form, SourceRootId(0));
    db.set_file_source_root(data_processor_xml, SourceRootId(0));
    db.set_file_source_root(report_xml, SourceRootId(0));
    if extension_module.is_some() {
        db.set_file_source_root(extension_form, SourceRootId(0));
    }
    db.set_file_text(document_form, DOCUMENT_FORM_MODULE);
    db.set_file_text(common_form, COMMON_FORM_MODULE);
    db.set_file_text(document_xml, DOCUMENT_XML);
    db.set_file_text(data_processor_form, DATA_PROCESSOR_FORM_MODULE);
    db.set_file_text(report_form, REPORT_FORM_MODULE);
    db.set_file_text(data_processor_xml, DATA_PROCESSOR_XML);
    db.set_file_text(report_xml, REPORT_XML);
    if let Some(module) = extension_module {
        db.set_file_text(extension_form, module);
        db.set_all_config_paths(
            vec![(None, designer.clone()), (Some("Расширение".to_string()), extension.clone())],
            Some(bsl_metadata::ExtensionScope::InfoBase),
        );
        db.set_metadata_listing(&extension.to_string_lossy(), empty_listing_data());
    } else {
        db.set_all_config_paths(vec![(None, designer.clone())], None);
    }
    db.set_metadata_listing(
        &designer.to_string_lossy(),
        MetadataListingData {
            entries: vec![
                MdoEntry {
                    kind: bsl_metadata::MdoType::Document,
                    name: "Документ1".to_string(),
                    main: document_xml,
                    predefined: None,
                },
                MdoEntry {
                    kind: bsl_metadata::MdoType::DataProcessor,
                    name: "ТестоваяОбработка".to_string(),
                    main: data_processor_xml,
                    predefined: None,
                },
                MdoEntry {
                    kind: bsl_metadata::MdoType::Report,
                    name: "ТестовыйОтчёт".to_string(),
                    main: report_xml,
                    predefined: None,
                },
            ],
            ..empty_listing_data()
        },
    );
    db
}

fn by_name(db: &RootDatabaseImpl, symbol: &str) -> Option<ide::SymbolInfoCard> {
    symbol_info(
        db,
        &SymbolInfoRequest {
            symbol: Some(symbol.to_string()),
            position: None,
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            // Form-handler `graph_id` is encoded relative to this root; the fixtures live under
            // the designer root, so a handler path strips to `Documents/…/Module.bsl`.
            workspace_root: Some(ide::StripRoot::resolve(&designer_fixture_path())),
        },
    )
}

fn by_name_at(db: &RootDatabaseImpl, symbol: &str, file_id: FileId) -> Option<ide::SymbolInfoCard> {
    symbol_info(
        db,
        &SymbolInfoRequest {
            symbol: Some(symbol.to_string()),
            position: Some(SymbolPosition { file_id, line: 0, column: 0 }),
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    )
}

fn setup_applied_visibility() -> RootDatabaseImpl {
    let roots = ["/base", "/extension-a", "/extension-b"];
    let paths = vec![
        (None, PathBuf::from(roots[0])),
        (Some("РасширениеА".to_string()), PathBuf::from(roots[1])),
        (Some("РасширениеБ".to_string()), PathBuf::from(roots[2])),
    ];
    let mut db = RootDatabaseImpl::new();
    db.set_workspace_configs_snapshot(WorkspaceConfigsSnapshot {
        walked_paths: Vec::new(),
        external_owners: Vec::new(),
        compilation_overrides: Default::default(),
        extension_scopes: paths
            .iter()
            .map(|(label, _)| label.as_ref().map(|_| bsl_metadata::ExtensionScope::InfoBase))
            .collect(),
        kinds: ide_db::metadata::RootKind::from_labels(&paths),
        canonical_paths: paths.iter().map(|(_, path)| path.clone()).collect(),
        paths,
        closures: vec![vec![], vec![], vec![]],
        topological_order: vec![0, 1, 2],
        fingerprint: Some("symbol-info-visibility".to_string()),
        source_exclusions: Default::default(),
    });

    let mut file_set = FileSet::new();
    for (index, root) in roots.iter().enumerate() {
        file_set.insert(FileId(index as u32), VfsPath::new(format!("{root}/Catalogs/Товары.xml")));
        file_set.insert(
            FileId((index + 3) as u32),
            VfsPath::new(format!("{root}/Catalogs/Товары/Ext/ObjectModule.bsl")),
        );
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));

    let attributes = ["Цвет", "ТолькоА", "ТолькоБ"];
    let exports = ["Базовый", "ТолькоА", "ТолькоБ"];
    for index in 0..3 {
        let xml = FileId(index as u32);
        let module = FileId((index + 3) as u32);
        db.set_file_source_root(xml, SourceRootId(0));
        db.set_file_source_root(module, SourceRootId(0));
        db.set_file_text(
            xml,
            &CFE_CATALOG_XML
                .replace("<Name>Цвет</Name>", &format!("<Name>{}</Name>", attributes[index])),
        );
        db.set_file_text(
            module,
            &format!("Процедура {}() Экспорт\nКонецПроцедуры\n", exports[index]),
        );
        db.set_metadata_listing(
            roots[index],
            MetadataListingData {
                entries: vec![MdoEntry {
                    kind: bsl_metadata::MdoType::Catalog,
                    name: "Товары".to_string(),
                    main: xml,
                    predefined: None,
                }],
                ..empty_listing_data()
            },
        );
    }
    db
}

fn setup_form_resolution_visibility(with_base_module: bool) -> (RootDatabaseImpl, PathBuf) {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-form-visibility");
    let roots =
        [temp_root.join("base"), temp_root.join("extension-a"), temp_root.join("extension-b")];
    for root in &roots {
        let ext = root.join("Documents/Документ1/Forms/ФормаДокумента/Ext");
        std::fs::create_dir_all(ext.join("Form")).unwrap();
        std::fs::write(ext.join("Form.xml"), DOCUMENT_FORM_XML).unwrap();
    }
    let paths = vec![
        (None, roots[0].clone()),
        (Some("РасширениеА".to_string()), roots[1].clone()),
        (Some("РасширениеБ".to_string()), roots[2].clone()),
    ];
    let mut db = RootDatabaseImpl::new();
    db.set_workspace_configs_snapshot(WorkspaceConfigsSnapshot {
        walked_paths: Vec::new(),
        external_owners: Vec::new(),
        compilation_overrides: Default::default(),
        extension_scopes: paths
            .iter()
            .map(|(label, _)| label.as_ref().map(|_| bsl_metadata::ExtensionScope::InfoBase))
            .collect(),
        kinds: ide_db::metadata::RootKind::from_labels(&paths),
        canonical_paths: paths.iter().map(|(_, path)| path.clone()).collect(),
        paths,
        closures: vec![vec![], vec![], vec![]],
        topological_order: vec![0, 1, 2],
        fingerprint: Some("form-resolution-visibility".to_string()),
        source_exclusions: Default::default(),
    });

    let xml = FileId(0);
    let extension_a_xml = FileId(1);
    let extension_b_xml = FileId(2);
    let extension_a = FileId(3);
    let extension_b = FileId(4);
    let base = FileId(5);
    let mut file_set = FileSet::new();
    file_set.insert(xml, VfsPath::from(roots[0].join("Documents/Документ1.xml")));
    file_set.insert(extension_a_xml, VfsPath::from(roots[1].join("Documents/Документ1.xml")));
    file_set.insert(extension_b_xml, VfsPath::from(roots[2].join("Documents/Документ1.xml")));
    file_set.insert(
        extension_a,
        VfsPath::from(
            roots[1].join("Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl"),
        ),
    );
    file_set.insert(
        extension_b,
        VfsPath::from(
            roots[2].join("Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl"),
        ),
    );
    if with_base_module {
        file_set.insert(
            base,
            VfsPath::from(
                roots[0].join("Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl"),
            ),
        );
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for file in [xml, extension_a_xml, extension_b_xml, extension_a, extension_b] {
        db.set_file_source_root(file, SourceRootId(0));
    }
    if with_base_module {
        db.set_file_source_root(base, SourceRootId(0));
    }
    db.set_file_text(xml, DOCUMENT_XML);
    db.set_file_text(extension_a_xml, DOCUMENT_XML);
    db.set_file_text(extension_b_xml, DOCUMENT_XML);
    db.set_file_text(
        extension_a,
        "Процедура ЛокальныйА()\nКонецПроцедуры\nПроцедура Одноименный()\nКонецПроцедуры\n",
    );
    db.set_file_text(
        extension_b,
        "Процедура ЛокальныйБ()\nКонецПроцедуры\nПроцедура Одноименный()\nКонецПроцедуры\n",
    );
    if with_base_module {
        db.set_file_text(
            base,
            "Процедура ЛокальныйОсновной()\nКонецПроцедуры\nПроцедура Одноименный()\nКонецПроцедуры\n",
        );
    }
    db.set_metadata_listing(
        &roots[0].to_string_lossy(),
        MetadataListingData {
            entries: vec![MdoEntry {
                kind: bsl_metadata::MdoType::Document,
                name: "Документ1".to_string(),
                main: xml,
                predefined: None,
            }],
            ..empty_listing_data()
        },
    );
    for (root, main) in [(&roots[1], extension_a_xml), (&roots[2], extension_b_xml)] {
        db.set_metadata_listing(
            &root.to_string_lossy(),
            MetadataListingData {
                entries: vec![MdoEntry {
                    kind: bsl_metadata::MdoType::Document,
                    name: "Документ1".to_string(),
                    main,
                    predefined: None,
                }],
                ..empty_listing_data()
            },
        );
    }
    (db, temp_root)
}

const COMMON_MODULE: &str = r#"
//- /CommonModules/МойМодуль/Ext/Module.bsl
// Складывает два числа.
Функция Сложить(А, Б) Экспорт
    Возврат А + Б;
КонецФункции

Процедура ВнутренняяПроцедура()
КонецПроцедуры

Функция СУмолчаниями(Знач Ссылка, Флаг = Ложь, Значение = Неопределено) Экспорт
    Возврат Ссылка;
КонецФункции

Функция СоСтрокой(Текст = "Иван  Петров") Экспорт
    Возврат Текст;
КонецФункции

//- /test.bsl
Процедура Тест(Парам)
    Б = Парам;
КонецПроцедуры
"#;

const OBJECT_MODULE: &str = r#"
//- /Documents/Документ1/Ext/ObjectModule.bsl
Процедура ПубличныйМетод() Экспорт
КонецПроцедуры

Процедура ПриватныйМетод()
КонецПроцедуры

//- /test.bsl
Процедура Тест()
КонецПроцедуры
"#;

#[test]
fn common_module_method_by_qualified_name() {
    let (db, _) = setup_bsl(COMMON_MODULE);
    let card = by_name(&db, "МойМодуль.Сложить").expect("resident resolves the method");
    assert_eq!(card.kind, "function");
    assert_eq!(card.symbol, "МойМодуль.Сложить");
    let container = card.container.expect("method carries a container");
    assert_eq!(container.kind, "ОбщийМодуль");
    assert_eq!(container.name, "МойМодуль");
    let signature = card.signature.expect("signature rendered");
    // A definition-site declaration: keyword + bare name, no call qualifier, export marker kept.
    assert!(
        signature.starts_with("Функция Сложить("),
        "declaration starts with keyword+bare name: {signature:?}"
    );
    assert!(
        !signature.contains("МойМодуль"),
        "qualifier must not leak into the declaration: {signature:?}"
    );
    assert!(signature.contains("Экспорт"), "export marker present: {signature:?}");
    let def = card.definition.expect("definition site");
    assert!(def.line >= 1);
    assert!(def.snippet.is_some());
}

#[test]
fn definition_path_survives_a_narrowed_section_filter() {
    let (db, _) = setup_bsl(COMMON_MODULE);
    let card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: Some("МойМодуль.Сложить".to_string()),
            position: None,
            locale: ide::Locale::default(),
            sections: SymbolInfoSections { definition: false, type_: true, doc: false },
            workspace_root: None,
        },
    )
    .expect("resident resolves the method");
    assert!(card.definition.is_none());
    assert!(card.definitions.is_empty());
    assert!(card.definition_path.is_some());
    assert!(card.graph_id.is_some());
}

#[test]
fn declaration_renders_by_value_marker_and_default_values() {
    let (db, _) = setup_bsl(COMMON_MODULE);
    let card = by_name(&db, "МойМодуль.СУмолчаниями").expect("resident resolves the method");
    let signature = card.signature.expect("signature rendered");
    // The declaration keeps `Знач` and the default-value expressions, and drops the qualifier.
    assert_eq!(
        signature,
        "Функция СУмолчаниями(Знач Ссылка, Флаг = Ложь, Значение = Неопределено) Экспорт",
        "faithful declaration with Знач + defaults: {signature:?}"
    );
}

#[test]
fn string_literal_default_keeps_internal_spaces() {
    let (db, _) = setup_bsl(COMMON_MODULE);
    let card = by_name(&db, "МойМодуль.СоСтрокой").expect("resident resolves the method");
    let signature = card.signature.expect("signature rendered");
    // A single-line string-literal default must survive verbatim — its internal double space is
    // not collapsed (only multi-line defaults are whitespace-normalised).
    assert_eq!(
        signature, "Функция СоСтрокой(Текст = \"Иван  Петров\") Экспорт",
        "string default preserved: {signature:?}"
    );
}

#[test]
fn non_exported_common_module_method_does_not_resolve() {
    // Only exported common-module methods are addressable by qualified name.
    let (db, _) = setup_bsl(COMMON_MODULE);
    assert!(by_name(&db, "МойМодуль.ВнутренняяПроцедура").is_none());
}

#[test]
fn unknown_symbol_is_a_miss_not_a_panic() {
    let (db, _) = setup_bsl(COMMON_MODULE);
    // A resident miss returns None; the adapter offers graph candidates.
    assert!(by_name(&db, "НетТакогоМодуля.НетТакогоМетода").is_none());
}

#[test]
fn metadata_object_card_lists_members() {
    let db = setup_catalog();
    let card = by_name(&db, "Справочник.Справочник1").expect("object resolves");
    assert_eq!(card.kind, "metadata object");
    let container = card.container.expect("object container");
    assert_eq!(container.kind, "Справочник");
    assert!(
        card.members.iter().any(|m| m.name == "Реквизит1" && m.kind == "Реквизит"),
        "members were {:?}",
        card.members
    );
}

#[test]
fn metadata_attribute_card_has_type_and_ownership() {
    let db = setup_catalog();
    let card = by_name(&db, "Справочник.Справочник1.Реквизит1").expect("attribute resolves");
    assert_eq!(card.kind, "attribute");
    assert!(card.return_type.is_some(), "attribute carries its type");
    let container = card.container.expect("attribute ownership");
    assert_eq!(container.kind, "Справочник");
    assert_eq!(container.name, "Справочник1");
}

#[test]
fn symbol_info_whole_object_form_card_lists_attributes_items_and_handlers() {
    // Given: a resident db with the real document form fixture.
    let db = setup_forms();

    // When: resolving the qualified object-owned form name with the `Форма` marker.
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").expect("form resolves");

    // Then: the card describes the form structure rather than an object method.
    assert_eq!(card.kind, "form");
    let container = card.container.expect("form container");
    assert_eq!(container.kind, "Форма");
    assert_eq!(container.name, "Документ1.ФормаДокумента");
    assert!(
        card.signature.as_deref().is_some_and(|s| s.contains("реквизит") && s.contains("элемент")),
        "signature was {:?}",
        card.signature
    );
    assert!(
        card.members.iter().any(|m| m.name == "Объект" && m.kind.contains("Реквизит")),
        "members were {:?}",
        card.members
    );
    assert!(
        card.members.iter().any(|m| m.name == "Реквизит1" && m.kind == "ПолеФормы"),
        "members were {:?}",
        card.members
    );
    assert!(
        card.members.iter().any(|m| m.name == "ПриЗаписиНаСервере" && m.kind == "Обработчик"),
        "members were {:?}",
        card.members
    );
    assert!(card.graph_id.is_none(), "whole-form card must not carry usages id");
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn managed_form_full_and_exact_queries_share_candidates_and_keep_private_fallback() {
    let mut db = setup_forms();
    db.set_file_text(
        FileId(0),
        "Процедура Реквизит1() Экспорт\nКонецПроцедуры\n\
         Процедура ЗакрытыйHelper()\nКонецПроцедуры\n",
    );

    let full = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    assert!(full.members.iter().any(|member| {
        member.name == "Реквизит1" && member.origin == ide::SymbolMemberOrigin::Module
    }));
    assert!(full.members.iter().any(|member| member.origin == ide::SymbolMemberOrigin::Platform));

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Реквизит1").unwrap();
    assert_eq!(exact.kind, "member candidates");
    assert_eq!(
        exact.members.iter().map(|member| member.origin).collect::<Vec<_>>(),
        [ide::SymbolMemberOrigin::Metadata, ide::SymbolMemberOrigin::Module]
    );

    let helper = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ЗакрытыйHelper")
        .expect("non-exported local method remains the fallback");
    assert_eq!(helper.kind, "procedure");
    assert!(helper.signature.as_deref().is_some_and(|value| value.contains("ЗакрытыйHelper")));
}

/// A local method keeps its card when the platform form type declares the same name.
///
/// `ФормаКлиентскогоПриложения` brings 41 methods — `Закрыть`, `Открыть`,
/// `ПроверитьЗаполнение` — and a form module routinely declares a handler named after one of
/// them. The fallback that answers by the module's own method must not be shadowed by the
/// platform member that merely shares the name.
#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn managed_form_local_method_survives_a_platform_name_collision() {
    let mut db = setup_forms();
    db.set_file_text(FileId(0), "Процедура Закрыть()\nКонецПроцедуры\n");

    let full = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    assert!(
        full.members
            .iter()
            .any(|member| member.name == "Закрыть"
                && member.origin == ide::SymbolMemberOrigin::Platform),
        "стенд обязан содержать платформенное имя-двойник, иначе проверка холостая"
    );

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Закрыть")
        .expect("локальный метод формы остаётся адресуемым");
    assert_eq!(exact.kind, "procedure", "{exact:?}");
    assert!(exact.signature.as_deref().is_some_and(|value| value.contains("Закрыть")));
}

#[test]
fn managed_form_uses_effective_extension_exports_for_full_and_exact_cards() {
    let mut db = setup_forms_with_extension(Some(
        "Процедура ТолькоРасширение() Экспорт\nКонецПроцедуры\n\
         &Вместо(\"Замещаемый\")\nПроцедура РасширениеВместо()\nКонецПроцедуры\n\
         &Перед(\"Обернутый\")\nПроцедура РасширениеПеред()\nКонецПроцедуры\n",
    ));
    db.set_file_text(
        FileId(0),
        "Процедура Замещаемый() Экспорт\nКонецПроцедуры\n\
         Процедура Обернутый() Экспорт\nКонецПроцедуры\n",
    );

    let full = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    assert!(full.members.iter().any(|member| {
        member.name == "ТолькоРасширение"
            && member.source_extension.as_deref() == Some("Расширение")
    }));
    let replaced =
        full.members.iter().filter(|member| member.name == "Замещаемый").collect::<Vec<_>>();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].source_extension.as_deref(), Some("Расширение"));

    let extension_only = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ТолькоРасширение")
        .expect("extension-only export remains an exact candidate");
    assert_eq!(extension_only.kind, "member candidates");
    assert_eq!(extension_only.members.len(), 1);
    assert_eq!(extension_only.members[0].source_extension.as_deref(), Some("Расширение"));

    let wrapped = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Обернутый")
        .expect("base and before candidates remain separate");
    assert_eq!(wrapped.kind, "member candidates");
    assert_eq!(wrapped.members.len(), 2);
    assert!(wrapped.members.iter().any(|member| member.source_extension.is_none()));
    assert!(wrapped
        .members
        .iter()
        .any(|member| { member.source_extension.as_deref() == Some("Расширение") }));
}

#[test]
fn managed_form_position_excludes_an_invisible_extension_module() {
    let db =
        setup_forms_with_extension(Some("Процедура ТолькоРасширение() Экспорт\nКонецПроцедуры\n"));

    let designer = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    assert!(designer.members.iter().any(|member| member.name == "ТолькоРасширение"));

    let from_base = by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента", FileId(0)).unwrap();
    assert!(from_base.members.iter().all(|member| member.name != "ТолькоРасширение"));
}

#[test]
fn managed_form_position_resolves_only_a_visible_form_module() {
    let (db, temp_root) = setup_form_resolution_visibility(true);
    let (extension_a, extension_b, base) = (FileId(3), FileId(4), FileId(5));
    let found = |method: &str, position: FileId| {
        by_name_at(&db, &format!("Документ.Документ1.Форма.ФормаДокумента.{method}"), position)
            .map(|card| card.definition_path.expect("a method card names its module"))
    };
    let module = |root: &str| {
        let root = temp_root.join(root).to_string_lossy().replace('\\', "/");
        move |path: Option<String>| path.is_some_and(|path| path.replace('\\', "/").contains(&root))
    };
    let (in_a, in_b, in_base) = (module("extension-a"), module("extension-b"), module("base"));

    assert!(in_a(found("ЛокальныйА", extension_a)));
    assert!(in_b(found("ЛокальныйБ", extension_b)));
    assert_eq!(found("ЛокальныйА", extension_b), None);
    assert_eq!(found("ЛокальныйБ", extension_a), None);
    assert_eq!(found("ЛокальныйА", base), None);

    for position in [extension_a, extension_b, base] {
        assert!(in_base(found("ЛокальныйОсновной", position)), "{position:?}");
    }
    assert!(in_a(found("Одноименный", extension_a)));
    assert!(in_b(found("Одноименный", extension_b)));
    assert!(in_base(found("Одноименный", base)));
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn managed_form_position_excludes_sibling_extension_without_base_module() {
    let (db, temp_root) = setup_form_resolution_visibility(false);
    let (extension_a, extension_b) = (FileId(3), FileId(4));

    assert!(by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.ЛокальныйА", extension_a)
        .is_some());
    assert!(by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.ЛокальныйБ", extension_b)
        .is_some());
    assert!(by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.ЛокальныйА", extension_b)
        .is_none());
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn managed_form_platform_extensions_follow_main_attribute_type() {
    let db = setup_forms();
    let document = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    let processing = by_name(&db, "Обработка.ТестоваяОбработка.Форма.Форма").unwrap();
    let report = by_name(&db, "Отчет.ТестовыйОтчёт.Форма.Форма").unwrap();

    let document_member = document
        .members
        .iter()
        .find(|member| member.name == "ПриЗаписиПерепроводить")
        .expect("document form extension property");
    assert_eq!(
        document_member.availability.context_status,
        ide::SymbolMemberContextStatus::NotEvaluated
    );
    assert!(document_member.availability.contexts.as_ref().is_some_and(|contexts| {
        contexts.contains(&"thin_client") && contexts.contains(&"server")
    }));
    assert!(document.members.iter().all(|member| member.name != "СкомпоноватьРезультат"));

    assert!(processing
        .members
        .iter()
        .any(|member| member.name == "ПолучитьНавигационнуюСсылкуОбработки"));
    assert!(processing.members.iter().all(|member| member.name != "ПриЗаписиПерепроводить"));

    assert!(report.members.iter().any(|member| member.name == "СкомпоноватьРезультат"));
    assert!(report.members.iter().all(|member| member.name != "ПриЗаписиПерепроводить"));
}

#[test]
fn symbol_info_form_main_attribute_card_has_lowered_type_and_form_container() {
    // Given: a resident db with a managed document form.
    let db = setup_forms();

    // When: resolving the form's main attribute by member name.
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Объект")
        .expect("form attribute resolves");

    // Then: the attribute card is typed and owned by the form, not by the metadata object directly.
    assert_eq!(card.kind, "form attribute");
    assert!(
        card.return_type.as_deref().is_some_and(|ty| ty.contains("Документ1")),
        "return_type was {:?}",
        card.return_type
    );
    let container = card.container.expect("form attribute container");
    assert_eq!(container.kind, "Форма");
    assert_eq!(container.name, "Документ1.ФормаДокумента");
    assert!(card.graph_id.is_none(), "form attribute card must not carry usages id");
}

#[test]
fn symbol_info_form_item_card_shows_inferred_data_path_type() {
    // Given: a resident db with a form item bound to `Объект.Реквизит1`.
    let db = setup_forms();

    // When: resolving the item by form-qualified member name.
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Реквизит1")
        .expect("form item resolves");

    // Then: the item card exposes its control kind and data binding without graph usages.
    assert_eq!(card.kind, "form item");
    assert_eq!(card.return_type.as_deref(), Some("ПолеФормы:Объект.Реквизит1 -> Строка"));
    assert!(
        card.signature.as_deref().is_some_and(|s| s.contains("Объект.Реквизит1")),
        "signature should show data_path, got {:?}",
        card.signature
    );
    assert!(card.graph_id.is_none(), "form item card must not carry usages id");
}

#[test]
fn symbol_info_non_exported_form_handler_resolves_with_file_graph_id() {
    // Given: a non-export form event handler in a real form module.
    let db = setup_forms();

    // When: resolving the handler through the form member grammar.
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ПриЗаписиНаСервере")
        .expect("form handler resolves without export gate");

    // Then: the normal method card is returned and the graph id uses the file fallback form.
    assert_eq!(card.kind, "procedure");
    assert!(
        card.signature.as_deref().is_some_and(|s| s.starts_with("Процедура ПриЗаписиНаСервере(")),
        "signature was {:?}",
        card.signature
    );
    assert!(
        card.graph_id
            .as_deref()
            .is_some_and(|id| id.starts_with("method/file/Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl::ПриЗаписиНаСервере")),
        "graph_id was {:?}",
        card.graph_id
    );
    let container = card.container.expect("form handler container");
    assert_eq!(container.kind, "Форма");
    assert_eq!(container.name, "Документ1.ФормаДокумента");
}

#[test]
fn form_handler_graph_id_is_relative_to_workspace_root_not_config() {
    // The graph builder encodes a form handler's fallback id relative to the WORKSPACE root
    // (the resident's source_dir), which in a real install differs from the config root
    // (`<workspace>/src/cf`). Regression guard: the id must track the workspace root passed in.
    let db = setup_forms();
    let designer = designer_fixture_path();
    let symbol = "Документ.Документ1.Форма.ФормаДокумента.ПриЗаписиНаСервере";

    // Workspace root at the fixture's PARENT → the fixture dir becomes part of the rel.
    let card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: Some(symbol.to_string()),
            position: None,
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: designer.parent().map(ide::StripRoot::resolve),
        },
    )
    .expect("handler resolves");
    let base = designer.file_name().unwrap().to_string_lossy();
    assert!(
        card.graph_id.as_deref().is_some_and(|id| id.starts_with(&format!(
            "method/file/{base}/Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl::ПриЗаписиНаСервере"
        ))),
        "graph id must be relative to the workspace root: {:?}",
        card.graph_id
    );

    // No workspace root → an absolute path has no resolvable rel → no graph id (usages off),
    // but the card itself still resolves.
    let card_no_root = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: Some(symbol.to_string()),
            position: None,
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    )
    .expect("handler still resolves without a workspace root");
    assert!(card_no_root.graph_id.is_none(), "no root ⇒ no graph id: {:?}", card_no_root.graph_id);
}

#[test]
fn symbol_info_non_event_form_module_method_resolves_without_xml_handler() {
    // Given: a non-export form module procedure that is not listed in Form.xml events.
    let db = setup_forms();

    // When: resolving it through the form member grammar.
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ТестОписанийОповещения")
        .expect("form module method resolves without XML handler entry");

    // Then: it is a normal form method card, not restricted to event handlers.
    assert_eq!(card.kind, "procedure");
    assert!(
        card.signature
            .as_deref()
            .is_some_and(|s| s.starts_with("Процедура ТестОписанийОповещения(")),
        "signature was {:?}",
        card.signature
    );
    assert!(
        card.graph_id
            .as_deref()
            .is_some_and(|id| id.starts_with("method/file/Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl::ТестОписанийОповещения")),
        "graph_id was {:?}",
        card.graph_id
    );
}

#[test]
fn managed_form_exact_query_answers_an_xml_handler_the_module_does_not_declare() {
    let mut db = setup_forms();
    db.set_file_text(FileId(0), "");

    let full = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    let listed = full
        .members
        .iter()
        .find(|member| member.name == "ПриЗаписиНаСервере")
        .expect("the full card lists the binding of Form.xml");

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ПриЗаписиНаСервере")
        .expect("the exact query knows what the full card shows");
    assert_eq!(exact.kind, "member candidates");
    assert_eq!(exact.members.len(), 1, "{:?}", exact.members);
    assert_eq!(exact.members[0].member_kind, listed.member_kind);
    assert_eq!(exact.members[0].origin, listed.origin);
}

#[test]
fn managed_form_exported_handler_is_answered_by_its_method_alone() {
    let mut db = setup_forms();
    db.set_file_text(FileId(0), "Процедура ПриЗаписиНаСервере() Экспорт\nКонецПроцедуры\n");

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ПриЗаписиНаСервере").unwrap();
    assert_eq!(exact.kind, "procedure", "{exact:?}");
    assert!(exact.graph_id.is_some());
}

#[test]
fn managed_form_exact_query_answers_an_exported_module_variable() {
    let mut db = setup_forms();
    db.set_file_text(FileId(0), "Перем ФлагФормы Экспорт;\nПерем Закрытая;\n");

    let full = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    assert!(full.members.iter().any(|member| member.name == "ФлагФормы"));

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ФлагФормы")
        .expect("the exact query knows what the full card shows");
    assert_eq!(exact.kind, "member candidates");
    assert_eq!(exact.members.len(), 1, "{:?}", exact.members);
    assert_eq!(exact.members[0].member_kind, "property");
    assert_eq!(exact.members[0].origin, ide::SymbolMemberOrigin::Module);

    assert!(by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Закрытая").is_none());
}

#[test]
fn managed_form_private_method_is_not_hidden_by_same_named_exported_variable() {
    let mut db = setup_forms();
    db.set_file_text(
        FileId(0),
        "Перем ПараметрыПечатиЛокально Экспорт;\nФункция ПараметрыПечатиЛокально()\nВозврат 1;\nКонецФункции\n",
    );

    let exact =
        by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ПараметрыПечатиЛокально").unwrap();
    assert_eq!(exact.kind, "function", "{exact:?}");
    assert!(exact.graph_id.is_some());
}

#[test]
fn managed_form_attribute_outranks_same_named_xml_handler() {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-form-attr-handler-collision");
    let ext = temp_root.join("Documents/Документ1/Forms/ФормаДокумента/Ext");
    std::fs::create_dir_all(ext.join("Form")).unwrap();
    std::fs::write(
        ext.join("Form.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.18">
    <Events>
        <Event name="OnWriteAtServer">ПриЗаписиНаСервере</Event>
    </Events>
    <Attributes>
        <Attribute name="ПриЗаписиНаСервере" id="1">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#,
    )
    .unwrap();

    let mut db = RootDatabaseImpl::new();
    let (form, xml) = (FileId(0), FileId(1));
    let mut file_set = FileSet::new();
    file_set.insert(form, VfsPath::from(ext.join("Form/Module.bsl")));
    file_set.insert(xml, VfsPath::from(temp_root.join("Documents/Документ1.xml")));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(form, SourceRootId(0));
    db.set_file_source_root(xml, SourceRootId(0));
    db.set_file_text(form, "");
    db.set_file_text(xml, DOCUMENT_XML);
    db.set_all_config_paths(vec![(None, temp_root.clone())], None);
    db.set_metadata_listing(
        &temp_root.to_string_lossy(),
        MetadataListingData {
            entries: vec![MdoEntry {
                kind: bsl_metadata::MdoType::Document,
                name: "Документ1".to_string(),
                main: xml,
                predefined: None,
            }],
            ..empty_listing_data()
        },
    );

    let exact = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.ПриЗаписиНаСервере").unwrap();
    assert_eq!(exact.kind, "form attribute", "{exact:?}");
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn managed_form_base_exported_method_is_not_shadowed_by_extension_private_method() {
    let mut db = setup_forms_with_extension(Some("Функция Замещаемый()\nКонецФункции\n"));
    db.set_file_text(FileId(0), "Процедура Замещаемый() Экспорт\nКонецПроцедуры\n");

    let exact = by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.Замещаемый", FileId(7))
        .expect("base exported method remains answerable from the extension module");
    assert_eq!(exact.kind, "procedure", "{exact:?}");
    assert!(
        exact.definition_path.as_deref().is_some_and(|path| !path.contains("/extension/")),
        "expected base definition path, got {:?}",
        exact.definition_path
    );
}

#[test]
fn managed_form_extension_ignores_historical_base_form_events() {
    let (db, temp_root) = setup_form_resolution_visibility(true);
    std::fs::copy(
        designer_fixture_path().parent().unwrap().join("inspection/managed.xml"),
        temp_root.join("extension-a/Documents/Документ1/Forms/ФормаДокумента/Ext/Form.xml"),
    )
    .unwrap();

    assert!(
        by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.Historical", FileId(3)).is_none()
    );
    let active = by_name_at(&db, "Документ.Документ1.Форма.ФормаДокумента.PrepareAfter", FileId(3))
        .expect("current extension event binding remains answerable");
    assert_eq!(active.members[0].member_kind, "handler");
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn common_form_extension_position_uses_its_own_dialog_and_exports() {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-common-form-extension");
    let base = temp_root.join("base");
    let extension = temp_root.join("extension");
    for (root, form_xml) in [
        (&base, DOCUMENT_FORM_XML),
        (
            &extension,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.18">
    <Attributes>
        <Attribute name="РеквизитРасширения" id="1">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#,
        ),
    ] {
        let ext = root.join("CommonForms/ОбщаяФорма/Ext");
        std::fs::create_dir_all(ext.join("Form")).unwrap();
        std::fs::write(ext.join("Form.xml"), form_xml).unwrap();
    }

    let mut db = RootDatabaseImpl::new();
    let (base_file, ext_file) = (FileId(0), FileId(1));
    let mut file_set = FileSet::new();
    file_set
        .insert(base_file, VfsPath::from(base.join("CommonForms/ОбщаяФорма/Ext/Form/Module.bsl")));
    file_set.insert(
        ext_file,
        VfsPath::from(extension.join("CommonForms/ОбщаяФорма/Ext/Form/Module.bsl")),
    );
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(base_file, SourceRootId(0));
    db.set_file_source_root(ext_file, SourceRootId(0));
    db.set_file_text(base_file, "Процедура БазовыйЭкспорт() Экспорт\nКонецПроцедуры\n");
    db.set_file_text(
        ext_file,
        "Процедура РасшЭкспорт() Экспорт\nКонецПроцедуры\nПроцедура РеквизитРасширения() Экспорт\nКонецПроцедуры\n",
    );
    db.set_all_config_paths(
        vec![(None, base.clone()), (Some("Расширение".to_string()), extension.clone())],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );

    let full = by_name_at(&db, "ОбщаяФорма.ОбщаяФорма", ext_file).unwrap();
    assert!(full.members.iter().any(|m| m.name == "РасшЭкспорт"));
    assert!(full.members.iter().all(|m| m.name != "БазовыйЭкспорт"));

    let exact = by_name_at(&db, "ОбщаяФорма.ОбщаяФорма.РасшЭкспорт", ext_file).unwrap();
    assert_eq!(exact.kind, "procedure", "{exact:?}");
    assert!(exact.definition_path.as_deref().is_some_and(|p| p.contains("/extension/")));
    assert!(by_name_at(&db, "ОбщаяФорма.ОбщаяФорма.БазовыйЭкспорт", ext_file).is_none());

    let collision = by_name_at(&db, "ОбщаяФорма.ОбщаяФорма.РеквизитРасширения", ext_file).unwrap();
    assert_eq!(collision.kind, "member candidates", "{collision:?}");
    let method = collision.members.iter().find(|m| m.member_kind == "method").unwrap();
    assert_eq!(method.source_extension.as_deref(), Some("Расширение"));

    let from_base = by_name_at(&db, "ОбщаяФорма.ОбщаяФорма.БазовыйЭкспорт", base_file).unwrap();
    assert_eq!(from_base.kind, "procedure", "{from_base:?}");
    assert!(from_base.definition_path.as_deref().is_some_and(|p| p.contains("/base/")));
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn symbol_info_whole_common_form_card_resolves_by_common_form_keyword() {
    // Given: a resident db with a real common form fixture.
    let db = setup_forms();

    // When: resolving the common form through the localized common-form keyword.
    let card = by_name(&db, "ОбщаяФорма.ТестоваяФорма").expect("common form resolves");

    // Then: it returns the form structure and does not require an owning metadata object.
    assert_eq!(card.kind, "form");
    let container = card.container.expect("common form container");
    assert_eq!(container.kind, "Форма");
    assert_eq!(container.name, "ТестоваяФорма");
    assert!(
        card.members.iter().any(|m| m.name == "ПередОткрытием" && m.kind == "Обработчик"),
        "members were {:?}",
        card.members
    );
    assert!(
        !card.members.iter().any(|m| (m.name == "КомандаОК" || m.name == "ПриСозданииНаСервере")
            && m.kind == "Обработчик"),
        "members were {:?}",
        card.members
    );
}

#[test]
fn managed_common_form_card_shows_the_exports_of_its_extensions() {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-common-form-exports");
    let (base, extension) = (temp_root.join("base"), temp_root.join("extension"));
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::new();
    for (file, root) in [(FileId(0), &base), (FileId(1), &extension)] {
        let ext = root.join("CommonForms/Общая/Ext");
        std::fs::create_dir_all(ext.join("Form")).unwrap();
        std::fs::write(ext.join("Form.xml"), DOCUMENT_FORM_XML).unwrap();
        file_set.insert(file, VfsPath::from(ext.join("Form/Module.bsl")));
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for (file, text) in [
        (FileId(0), "Перем Флаг Экспорт;\nПроцедура Базовая() Экспорт\nКонецПроцедуры\n"),
        (FileId(1), "Процедура Добавленная() Экспорт\nКонецПроцедуры\n"),
    ] {
        db.set_file_source_root(file, SourceRootId(0));
        db.set_file_text(file, text);
    }
    db.set_all_config_paths(
        vec![(None, base.clone()), (Some("Расширение".to_string()), extension.clone())],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    for root in [&base, &extension] {
        db.set_metadata_listing(&root.to_string_lossy(), empty_listing_data());
    }

    let card = by_name(&db, "ОбщаяФорма.Общая").expect("common form resolves");
    let exports: Vec<_> = card
        .members
        .iter()
        .filter(|member| member.origin == ide::SymbolMemberOrigin::Module)
        .map(|member| (member.name.as_str(), member.source_extension.as_deref()))
        .collect();
    assert_eq!(exports, [("Базовая", None), ("Добавленная", Some("Расширение")), ("Флаг", None)]);
    let exact_var = by_name(&db, "ОбщаяФорма.Общая.Флаг").expect("base exported variable resolves");
    assert_eq!(exact_var.members.len(), 1);
    assert_eq!(exact_var.members[0].member_kind, "property");
    assert_eq!(exact_var.members[0].source_extension, None);

    let base = by_name(&db, "ОбщаяФорма.Общая.Базовая").expect("a base export is answered");
    assert_eq!(base.kind, "procedure", "{base:?}");
    let added = by_name(&db, "ОбщаяФорма.Общая.Добавленная").expect("an added export is answered");
    assert_eq!(added.kind, "member candidates", "{added:?}");
    assert_eq!(added.members[0].source_extension.as_deref(), Some("Расширение"));
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn positional_applied_object_card_resolves_without_registered_roots() {
    let mut db = setup_catalog();
    db.set_all_config_paths(vec![], None);
    assert!(by_name_at(&db, "СправочникСсылка.Справочник1.Реквизит1", FileId(3)).is_some());
    assert!(by_name_at(&db, "СправочникОбъект.Справочник1.Реквизит1", FileId(3)).is_some());
}

#[test]
fn exact_export_lookup_matches_bsl_per_char_case_folding() {
    let mut db = setup_applied_visibility();
    db.set_file_text(FileId(3), "Перем ΟΔΟΣ Экспорт;\n");
    db.set_file_text(FileId(4), "Перем οδοσ Экспорт;\n");
    let card = by_name(&db, "СправочникОбъект.Товары.ΟΔΟΣ").expect("exact export resolves");
    assert_eq!(card.members.len(), 1);
    assert_eq!(card.members[0].source_extension.as_deref(), Some("РасширениеА"));

    db.set_file_text(FileId(0), &CFE_CATALOG_XML.replace("Цвет", "ΟΔΟΣ"));
    db.set_file_text(FileId(1), &CFE_CATALOG_XML.replace("Цвет", "οδοσ"));
    let attr =
        by_name_at(&db, "СправочникСсылка.Товары.οδοσ", FileId(4)).expect("metadata attr resolves");
    assert_eq!(attr.members.len(), 1);
    assert_eq!(attr.members[0].source_extension.as_deref(), Some("РасширениеА"));
}

#[test]
fn managed_form_server_method_replaced_under_if_server_keeps_only_replacement() {
    let mut db = setup_forms_with_extension(Some(
        "#Если Сервер Тогда\n&Вместо(\"Замещаемый\")\nПроцедура Замена()\nКонецПроцедуры\n#КонецЕсли\n",
    ));
    db.set_file_text(FileId(0), "&НаСервере\nПроцедура Замещаемый() Экспорт\nКонецПроцедуры\n");
    let card = by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Замещаемый")
        .expect("replaced server method resolves");
    assert_eq!(card.members.len(), 1);
    assert_eq!(card.members[0].source_extension.as_deref(), Some("Расширение"));

    let mut mobile_db = setup_forms_with_extension(Some(
        "#Если МобильныйКлиент Тогда\n&Вместо(\"Замещаемый\")\nПроцедура Замена()\nКонецПроцедуры\n#КонецЕсли\n",
    ));
    mobile_db.set_file_text(
        FileId(0),
        "#Если МобильныйКлиент Тогда\n&НаКлиенте\nПроцедура Замещаемый() Экспорт\nКонецПроцедуры\n#КонецЕсли\n",
    );
    let mut opts = mobile_db.env_options();
    let mobile = hir::execution_env::EnvFlags::MOBILE_CLIENT;
    opts.client_environments = opts.client_environments | mobile;
    opts.checked_environments = opts.checked_environments | mobile;
    mobile_db.set_env_options(opts);
    let mobile_card = by_name(&mobile_db, "Документ.Документ1.Форма.ФормаДокумента").unwrap();
    let mobile_owners: Vec<_> = mobile_card
        .members
        .iter()
        .filter(|m| m.name == "Замещаемый")
        .map(|m| m.source_extension.as_deref())
        .collect();
    assert_eq!(mobile_owners, [Some("Расширение")]);
}

#[test]
fn extension_common_form_own_dialog_isolates_exports_from_base_and_interceptors() {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-common-form-isolation");
    let (base, extension) = (temp_root.join("base"), temp_root.join("extension"));
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::new();
    for (file, root) in [(FileId(0), &base), (FileId(1), &extension)] {
        let ext = root.join("CommonForms/Общая/Ext");
        std::fs::create_dir_all(ext.join("Form")).unwrap();
        std::fs::write(ext.join("Form.xml"), DOCUMENT_FORM_XML).unwrap();
        file_set.insert(file, VfsPath::from(ext.join("Form/Module.bsl")));
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(FileId(0), SourceRootId(0));
    db.set_file_source_root(FileId(1), SourceRootId(0));
    db.set_file_text(FileId(0), "Процедура Базовая() Экспорт\nКонецПроцедуры\n");
    db.set_file_text(
        FileId(1),
        "#Если Клиент Тогда\nПерем Флаг Экспорт;\n#Иначе\nПерем ФЛАГ Экспорт;\n#КонецЕсли\n\
         &ИзменениеИКонтроль(\"Базовая\")\nПроцедура ИзмЗамена() Экспорт\n#Вставка\nА = 1;\n\
         #КонецВставки\nКонецПроцедуры\n\
         &Вместо(\"Базовая\")\nПроцедура Замена()\nКонецПроцедуры\n\
         Процедура Добавленная() Экспорт\nКонецПроцедуры\n",
    );
    db.set_all_config_paths(
        vec![(None, base.clone()), (Some("Расширение".to_string()), extension.clone())],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    for root in [&base, &extension] {
        db.set_metadata_listing(&root.to_string_lossy(), empty_listing_data());
    }

    // Inside extension's own common form dialog, neither base interceptors nor their internal
    // handler names leak, while disjoint conditional variables stay distinct.
    let full = by_name_at(&db, "ОбщаяФорма.Общая", FileId(1)).expect("own common form resolves");
    assert!(full.members.iter().any(|m| m.name == "Добавленная"));
    assert!(full.members.iter().all(|m| m.name != "Базовая" && m.name != "ИзмЗамена"));
    assert_eq!(
        full.members.iter().filter(|m| matches!(m.name.as_str(), "Флаг" | "ФЛАГ")).count(),
        2
    );
    assert!(by_name_at(&db, "ОбщаяФорма.Общая.Базовая", FileId(1)).is_none());

    // Without registered config roots, querying from FileId(1) still reads only FileId(1).
    db.set_all_config_paths(vec![], None);
    let unregistered =
        by_name_at(&db, "ОбщаяФорма.Общая", FileId(1)).expect("unregistered common form resolves");
    assert!(unregistered.members.iter().any(|m| m.name == "Добавленная"));
    assert!(unregistered.members.iter().all(|m| m.name != "Базовая"));
    std::fs::remove_dir_all(temp_root).unwrap();
}

#[test]
fn ordinary_form_keeps_legacy_full_card_and_exact_local_method() {
    let mut db = setup_forms();
    db.set_file_text(FileId(1), "Процедура ОбычныйHelper()\nКонецПроцедуры\n");

    let full = by_name(&db, "ОбщаяФорма.ТестоваяФорма").expect("ordinary form resolves");
    assert_eq!(full.kind, "form");
    assert!(full.members.iter().all(|member| {
        member.origin == ide::SymbolMemberOrigin::Metadata && member.source_extension.is_none()
    }));

    let exact = by_name(&db, "ОбщаяФорма.ТестоваяФорма.ОбычныйHelper")
        .expect("ordinary local method keeps legacy resolution");
    assert_eq!(exact.kind, "procedure");
    assert!(exact.signature.as_deref().is_some_and(|signature| {
        signature.starts_with("Процедура ОбычныйHelper(")
    }));
}

#[test]
fn symbol_info_bogus_form_or_form_member_is_a_miss() {
    // Given: a resident db with one document form fixture.
    let db = setup_forms();

    // When/Then: unknown form names and unknown form members remain resident misses.
    assert!(by_name(&db, "Документ.Документ1.Форма.Несуществующая").is_none());
    assert!(by_name(&db, "Документ.Документ1.Форма.ФормаДокумента.Несуществующий").is_none());
}

#[test]
fn symbol_info_english_form_marker_resolves_case_insensitively() {
    // Given: a resident db with a document form fixture.
    let db = setup_forms();

    // When: resolving with English keywords and mixed case.
    let card = by_name(&db, "Document.Документ1.fOrM.ФормаДокумента").expect("form resolves");

    // Then: the same whole-form card is returned.
    assert_eq!(card.kind, "form");
}

#[test]
fn plural_mdo_keyword_resolves_the_same_object() {
    let db = setup_catalog();
    // The MdoType keyword accepts the plural form too.
    let card = by_name(&db, "Справочники.Справочник1").expect("plural keyword resolves");
    assert_eq!(card.kind, "metadata object");
}

#[test]
fn named_applied_facets_resolve_without_mixing_surfaces() {
    let db = setup_catalog();
    let cases = [
        ("СправочникОбъект.Справочник1", "СправочникОбъект"),
        ("СправочникСсылка.Справочник1", "СправочникСсылка"),
        ("СправочникМенеджер.Справочник1", "СправочникМенеджер"),
        ("ОбработкаОбъект.ТестоваяОбработка", "ОбработкаОбъект"),
    ];
    for (symbol, expected_facet) in cases {
        let card = by_name(&db, symbol).unwrap_or_else(|| panic!("{symbol} must resolve"));
        assert_eq!(
            card.container.as_ref().map(|container| container.kind.as_str()),
            Some(expected_facet)
        );
    }

    assert!(
        !by_name(&db, "СправочникОбъект.Справочник1").unwrap().members.is_empty(),
        "the object facet keeps its metadata surface"
    );
    assert!(by_name(&db, "СправочникСсылка.Справочник1")
        .unwrap()
        .members
        .iter()
        .all(|member| member.origin != ide::SymbolMemberOrigin::Module));
    assert!(by_name(&db, "СправочникМенеджер.Справочник1")
        .unwrap()
        .members
        .iter()
        .all(|member| member.name != "ТолькоОбъект"));
    assert!(by_name(&db, "НеизвестнаяГрань.Справочник1").is_none());
    assert!(by_name(&db, "СправочникОбъект.НетТакого").is_none());
}

#[test]
fn applied_facet_position_uses_only_visible_extension_roots() {
    let db = setup_applied_visibility();
    let designer = by_name(&db, "СправочникОбъект.Товары").unwrap();
    assert!(designer.members.iter().any(|member| {
        member.name == "ТолькоБ" && member.source_extension.as_deref() == Some("РасширениеБ")
    }));

    let from_extension_a = by_name_at(&db, "СправочникОбъект.Товары", FileId(4)).unwrap();
    assert!(from_extension_a.members.iter().any(|member| {
        member.name == "ТолькоА" && member.source_extension.as_deref() == Some("РасширениеА")
    }));
    assert!(from_extension_a
        .members
        .iter()
        .all(|member| { member.source_extension.as_deref() != Some("РасширениеБ") }));
}

#[test]
fn applied_facet_exact_lookup_uses_the_same_member_collection() {
    let db = setup_catalog();
    let full = by_name(&db, "СправочникОбъект.Справочник1").unwrap();
    let exact = by_name(&db, "СправочникОбъект.Справочник1.Реквизит1").unwrap();

    assert_eq!(exact.kind, "member candidates");
    assert_eq!(exact.members.len(), 1);
    assert_eq!(exact.members[0].name, "Реквизит1");
    assert!(full.members.iter().any(|member| member == &exact.members[0]));
    assert!(by_name(&db, "СправочникОбъект.Справочник1.НетТакого").is_none());
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn object_facets_merge_effective_metadata_module_exports_and_platform_surface() {
    let db = setup_catalog();
    let catalog = by_name(&db, "СправочникОбъект.Справочник1").unwrap();

    assert!(catalog.members.iter().any(|member| {
        member.name == "Реквизит1" && member.origin == ide::SymbolMemberOrigin::Metadata
    }));
    assert!(catalog.members.iter().any(|member| {
        member.name == "ЭкспортныйМетод" && member.origin == ide::SymbolMemberOrigin::Module
    }));
    assert!(catalog.members.iter().any(|member| {
        member.name == "ЭкспортнаяПеременная"
            && member.member_kind == "property"
            && member.origin == ide::SymbolMemberOrigin::Module
    }));
    assert!(catalog.members.iter().any(|member| {
        member.kind == "СтандартныйРеквизит" && member.origin == ide::SymbolMemberOrigin::Platform
    }));
    assert!(catalog.members.iter().any(|member| {
        member.member_kind == "method" && member.origin == ide::SymbolMemberOrigin::Platform
    }));
    let exact = by_name(&db, "СправочникОбъект.Справочник1.ЭкспортныйМетод").unwrap();
    assert!(exact.members.iter().any(|member| {
        member.name == "ЭкспортныйМетод" && member.origin == ide::SymbolMemberOrigin::Module
    }));

    let processing = by_name(&db, "ОбработкаОбъект.ТестоваяОбработка").unwrap();
    assert!(!processing.members.is_empty(), "a module-less processor keeps platform members");
    assert!(processing
        .members
        .iter()
        .all(|member| member.origin != ide::SymbolMemberOrigin::Module));
}

#[test]
fn an_unread_object_module_does_not_hide_metadata_or_platform_members() {
    let mut db = setup_catalog();
    db.set_file_unreadable(FileId(3));

    let card = by_name(&db, "СправочникОбъект.Справочник1").unwrap();
    assert!(card.members.iter().any(|member| member.origin == ide::SymbolMemberOrigin::Metadata));
    assert!(card.members.iter().any(|member| member.origin == ide::SymbolMemberOrigin::Platform));
    assert!(card.members.iter().all(|member| member.origin != ide::SymbolMemberOrigin::Module));
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn reference_and_manager_facets_keep_their_own_surfaces() {
    let db = setup_catalog();

    let reference = by_name(&db, "СправочникСсылка.Справочник1").unwrap();
    assert!(reference.members.iter().any(|member| {
        member.name == "Реквизит1" && member.origin == ide::SymbolMemberOrigin::Metadata
    }));
    assert!(reference
        .members
        .iter()
        .any(|member| member.origin == ide::SymbolMemberOrigin::Platform));
    assert!(reference
        .members
        .iter()
        .all(|member| member.origin != ide::SymbolMemberOrigin::Module));

    let manager = by_name(&db, "СправочникМенеджер.Справочник1").unwrap();
    assert!(manager.members.iter().any(|member| {
        member.name == "ЭкспортнаяПеременнаяМенеджера"
            && member.member_kind == "property"
            && member.origin == ide::SymbolMemberOrigin::Module
    }));
    assert!(manager.members.iter().any(|member| {
        member.name == "ЭкспортныйМетодМенеджера"
            && member.origin == ide::SymbolMemberOrigin::Module
    }));
    assert!(manager.members.iter().any(|member| {
        member.member_kind == "method" && member.origin == ide::SymbolMemberOrigin::Platform
    }));
    assert!(manager.members.iter().all(|member| member.name != "ТолькоОбъект"));
    assert!(manager.members.iter().all(|member| member.name != "Реквизит1"));

    let exact =
        by_name(&db, "СправочникМенеджер.Справочник1.ЭкспортнаяПеременнаяМенеджера").unwrap();
    assert_eq!(exact.members.len(), 1);
    assert_eq!(exact.members[0].origin, ide::SymbolMemberOrigin::Module);

    let manager_type =
        hir::root_object_manager_type(&db, bsl_metadata::MdoType::Catalog, "Справочник1").unwrap();
    assert!(hir::Type::from_id(&db, FileId(4), manager_type)
        .has_field(&hir::Name::new("ЭкспортнаяПеременнаяМенеджера")));
}

#[test]
fn qualified_symbol_shape_rejects_empty_or_non_identifier_segments() {
    assert!(is_well_formed_symbol("СправочникОбъект.Справочник1"));
    for malformed in ["", ".Справочник1", "Справочник1.", "A..B", "A.B-C", "A.1B"]
    {
        assert!(!is_well_formed_symbol(malformed), "{malformed:?} must be malformed");
    }
}

#[test]
fn positional_local_or_parameter_resolves() {
    let (db, file_id) = setup_bsl(COMMON_MODULE);
    // `Б = Парам;` on line 1 (0-based) of /test.bsl; `Парам` starts at column 8.
    let card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: None,
            position: Some(SymbolPosition { file_id, line: 1, column: 8 }),
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    )
    .expect("positional resolution");
    assert_eq!(card.symbol, "Парам");
    assert!(matches!(card.kind, "parameter" | "local variable"), "unexpected kind {:?}", card.kind);

    // The position is how the caller got here, so the contract location must carry it. A
    // location without ranges means "the whole file", which would be strictly less than the
    // legacy `line` beside it.
    let def = card.definition.expect("definition site");
    assert_eq!(def.line, 2, "the legacy 1-based line stays as it was");
    let name = def.name_range.expect("a local names its own position");
    assert_eq!(name.start_line, 1, "0-based line of the same declaration");
    assert_eq!(name.start_character, 8);
    assert_eq!(name.end_character, 8 + "Парам".chars().count() as u32);
}

#[test]
fn positional_out_of_range_column_is_a_miss() {
    let (db, file_id) = setup_bsl(COMMON_MODULE);
    // Column 999 is past the end of `    Б = Парам;`; the resolver must not bleed into the next
    // line's token and answer for a symbol the caller never pointed at.
    let card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: None,
            position: Some(SymbolPosition { file_id, line: 1, column: 999 }),
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    );
    assert!(card.is_none(), "out-of-range column must be a miss, got {card:?}");
}

#[test]
fn exported_object_module_method_resolves_and_private_does_not() {
    let (db, _) = setup_bsl(OBJECT_MODULE);
    // A qualified `<Object>.<Method>` names an externally addressable method: only the exported
    // one resolves; the private object-module method is not a valid qualified symbol.
    assert!(
        by_name(&db, "Документ.Документ1.ПубличныйМетод").is_some(),
        "exported object-module method resolves"
    );
    assert!(
        by_name(&db, "Документ.Документ1.ПриватныйМетод").is_none(),
        "non-exported object-module method is not addressable by qualified name"
    );
}

#[test]
fn register_card_lists_dimensions() {
    let db = setup_register();
    let card = by_name(&db, "РегистрСведений.РегистрСведений1").expect("register resolves");
    assert_eq!(card.kind, "metadata object");
    let container = card.container.expect("register container");
    assert_eq!(container.kind, "РегистрСведений");
    assert!(
        card.members.iter().any(|m| m.name == "Справочник1" && m.kind == "Измерение"),
        "dimensions were {:?}",
        card.members
    );
}

#[test]
fn register_dimension_card_has_type_and_ownership() {
    let db = setup_register();
    let card = by_name(&db, "РегистрСведений.РегистрСведений1.Справочник1")
        .expect("register dimension resolves");
    assert_eq!(card.kind, "attribute");
    let container = card.container.expect("dimension ownership");
    assert!(
        container.kind.starts_with("РегистрСведений"),
        "container kind was {:?}",
        container.kind
    );
    assert_eq!(container.name, "РегистрСведений1");
}

/// A module whose first declaration line ends in a run of spaces, and a second one that does
/// not. The pair is the point: the second line reads the same under any implementation, so a
/// difference between the two answers can only come from how the trailing run is handled.
const TRAILING_WHITESPACE_MODULE: &str = "
//- /CommonModules/МойМодуль/Ext/Module.bsl
Функция СХвостом(А) Экспорт   
    Возврат А;
КонецФункции

Функция БезХвоста(А) Экспорт
    Возврат А;
КонецФункции
";

/// The declaration line a card publishes carries no trailing whitespace, whatever reads it
/// out of the file.
#[test]
fn a_declaration_line_is_published_without_its_trailing_whitespace() {
    let (db, _) = setup_bsl(TRAILING_WHITESPACE_MODULE);
    let snippet = |symbol: &str| {
        by_name(&db, symbol)
            .expect("resident resolves the method")
            .definition
            .expect("definition site")
            .snippet
            .expect("declaration line")
    };

    assert_eq!(snippet("МойМодуль.СХвостом"), "Функция СХвостом(А) Экспорт");
    // The control: a declaration with nothing to strip publishes the same bytes either way,
    // so the assertion above is about the trailing run and not about the reader at large.
    assert_eq!(snippet("МойМодуль.БезХвоста"), "Функция БезХвоста(А) Экспорт");
}

/// Every body an extension puts in place of a method or around it is a declaration of that
/// method, whichever annotation puts it there. An annotation that names another method adds none.
#[test]
fn a_method_card_lists_the_interceptors_of_every_annotation() {
    let temp_root = stdx::test_temp::unique_dir("bsl-analyzer-method-interceptors");
    let (base, extension) = (temp_root.join("base"), temp_root.join("extension"));
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::new();
    for (file, root) in [(FileId(0), &base), (FileId(1), &extension)] {
        file_set.insert(file, VfsPath::from(root.join("CommonModules/Общий/Ext/Module.bsl")));
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(FileId(0), SourceRootId(0));
    db.set_file_source_root(FileId(1), SourceRootId(0));
    db.set_file_text(
        FileId(0),
        "Процедура Правка(А) Экспорт\nКонецПроцедуры\n\
         Процедура Замена(А) Экспорт\nКонецПроцедуры\n\
         Процедура Обёртка(А) Экспорт\nКонецПроцедуры\n\
         Процедура Своя(А) Экспорт\nКонецПроцедуры\n",
    );
    db.set_file_text(
        FileId(1),
        "&ИзменениеИКонтроль(\"Правка\")\nПроцедура р_Правка(А)\n#Вставка\nА = 1;\n\
         #КонецВставки\nКонецПроцедуры\n\
         &Вместо(\"Замена\")\nПроцедура р_Замена(А)\nКонецПроцедуры\n\
         &Перед(\"Обёртка\")\nПроцедура р_Перед(А)\nКонецПроцедуры\n\
         &После(\"Обёртка\")\nПроцедура р_После(А)\nКонецПроцедуры\n\
         &ИзменениеИКонтроль(\"Своя\")\nПроцедура р_Своя()\nКонецПроцедуры\n",
    );
    db.set_all_config_paths(
        vec![(None, base.clone()), (Some("Расширение".to_string()), extension.clone())],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    let sites = |method: &str| -> Vec<(&str, Option<String>, Option<String>)> {
        by_name(&db, &format!("Общий.{method}"))
            .expect("the method resolves")
            .definitions
            .into_iter()
            .map(|site| (site.role.as_str(), site.source_extension, site.definition.snippet))
            .collect()
    };
    let own = Some("Расширение".to_string());

    for (method, expected) in [
        ("Правка", vec![("base", None), ("instead", own.clone())]),
        ("Замена", vec![("base", None), ("instead", own.clone())]),
        ("Обёртка", vec![("base", None), ("before", own.clone()), ("after", own.clone())]),
        // Its parameters differ from the base method's, so the extension does not apply it.
        ("Своя", vec![("base", None)]),
    ] {
        let found = sites(method);
        let places: Vec<_> = found.iter().map(|(role, from, _)| (*role, from.clone())).collect();
        assert_eq!(places, expected, "{method}: {found:?}");
    }
    assert!(sites("Правка")[1]
        .2
        .as_deref()
        .is_some_and(|line| line.contains("&ИзменениеИКонтроль(\"Правка\")")));
    std::fs::remove_dir_all(temp_root).unwrap();
}

/// An `&ИзменениеИКонтроль` interceptor is published only when it actually applies to the
/// target: compilation modes must overlap, conditional base overloads are all checked, and an
/// extension cannot intercept another extension's added method outside its dependency chain.
#[test]
fn change_and_validate_site_requires_applicable_target() {
    let mut db = setup_applied_visibility();
    db.set_file_text(
        FileId(3),
        "#Если Сервер Тогда\n\
         Процедура РазныеРежимы() Экспорт\nКонецПроцедуры\n\
         Процедура Условная(А) Экспорт\nКонецПроцедуры\n\
         #КонецЕсли\n\
         #Если Клиент Тогда\n\
         Процедура Условная(А, Б) Экспорт\nКонецПроцедуры\n\
         #КонецЕсли\n",
    );
    db.set_file_text(
        FileId(4),
        "#Если Не Сервер Тогда\n\
         &ИзменениеИКонтроль(\"РазныеРежимы\")\n\
         Процедура р_РазныеРежимы()\n#Вставка\nА = 1;\n#КонецВставки\nКонецПроцедуры\n\
         #КонецЕсли\n\
         #Если Клиент Тогда\n\
         &ИзменениеИКонтроль(\"Условная\")\n\
         Процедура р_Условная(А, Б)\n#Вставка\nА = Б;\n#КонецВставки\nКонецПроцедуры\n\
         #КонецЕсли\n\
         Процедура ТолькоА() Экспорт\nКонецПроцедуры\n",
    );
    db.set_file_text(
        FileId(5),
        "&ИзменениеИКонтроль(\"ТолькоА\")\n\
         Процедура р_ТолькоА()\n#Вставка\nА = 1;\n#КонецВставки\nКонецПроцедуры\n",
    );

    let roles = |db: &RootDatabaseImpl, symbol: &str| -> Vec<String> {
        by_name(db, symbol)
            .expect("the method resolves")
            .definitions
            .into_iter()
            .map(|site| site.role.as_str().to_string())
            .collect()
    };

    assert_eq!(
        roles(&db, "Справочник.Товары.РазныеРежимы"),
        vec!["base"],
        "disjoint #Если compilation modes must not publish a false instead site"
    );
    assert_eq!(
        roles(&db, "Справочник.Товары.Условная"),
        vec!["base", "instead"],
        "matching second conditional declaration with overlapping mode must publish instead"
    );
    assert_eq!(
        roles(&db, "Справочник.Товары.ТолькоА"),
        vec!["base"],
        "an extension outside the dependency chain cannot intercept another extension's method"
    );

    // Control: once РасширениеБ declares a dependency on РасширениеА, the same interceptor applies.
    let mut snapshot = (*db.workspace_configs_snapshot()).clone();
    snapshot.closures[2] = vec![1];
    db.set_workspace_configs_snapshot(snapshot);
    assert_eq!(
        roles(&db, "Справочник.Товары.ТолькоА"),
        vec!["base", "instead"],
        "a dependent extension's interceptor of an earlier extension's added method applies"
    );
}

/// Asking for a symbol card at a module variable's declaration must not attach interceptors of
/// a same-named method in the same module.
#[test]
fn positional_variable_card_does_not_attach_same_named_method_interceptors() {
    let mut db = setup_applied_visibility();
    db.set_file_text(FileId(3), "Перем Правка;\nПроцедура Правка() Экспорт\nКонецПроцедуры\n");
    db.set_file_text(
        FileId(4),
        "&ИзменениеИКонтроль(\"Правка\")\n\
         Процедура р_Правка()\n#Вставка\nА = 1;\n#КонецВставки\nКонецПроцедуры\n",
    );

    let var_card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: None,
            position: Some(SymbolPosition { file_id: FileId(3), line: 0, column: 6 }),
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    )
    .expect("module variable resolves by position");
    assert_eq!(var_card.kind, "module variable");
    let var_roles: Vec<_> = var_card.definitions.iter().map(|d| d.role.as_str()).collect();
    assert_eq!(var_roles, vec!["base"], "a variable cannot be intercepted: {var_card:?}");

    // Control: the same-named method on the next line still lists its interceptor.
    let method_card = symbol_info(
        &db,
        &SymbolInfoRequest {
            symbol: None,
            position: Some(SymbolPosition { file_id: FileId(3), line: 1, column: 10 }),
            locale: ide::Locale::default(),
            sections: SymbolInfoSections::all(),
            workspace_root: None,
        },
    )
    .expect("method resolves by position");
    assert_eq!(method_card.kind, "method");
    let method_roles: Vec<_> = method_card.definitions.iter().map(|d| d.role.as_str()).collect();
    assert_eq!(
        method_roles,
        vec!["base", "instead"],
        "control method keeps instead: {method_card:?}"
    );
}

/// Positional resolution on one conditional branch of a method must not attach interceptors
/// that apply only to a sibling conditional branch of the same name.
#[test]
fn positional_conditional_method_card_matches_its_own_declaration() {
    let mut db = setup_applied_visibility();
    db.set_file_text(
        FileId(3),
        "#Если Сервер Тогда\n\
         Функция Правка()\n\
         Возврат 1;\n\
         КонецФункции\n\
         #Иначе\n\
         Процедура Правка() Экспорт\n\
         КонецПроцедуры\n\
         Процедура Рабочая() Экспорт\n\
         КонецПроцедуры\n\
         #КонецЕсли\n",
    );
    db.set_file_text(
        FileId(4),
        "#Если Не Сервер Тогда\n\
         &Перед(\"Правка\")\n\
         Процедура р_Перед()\n\
         КонецПроцедуры\n\
         &Перед(\"Рабочая\")\n\
         Процедура р_ПередРабочей()\n\
         КонецПроцедуры\n\
         #КонецЕсли\n",
    );

    let roles_at =
        |db: &RootDatabaseImpl, file_id: FileId, line: u32, column: u32| -> Vec<String> {
            symbol_info(
                db,
                &SymbolInfoRequest {
                    symbol: None,
                    position: Some(SymbolPosition { file_id, line, column }),
                    locale: ide::Locale::default(),
                    sections: SymbolInfoSections::all(),
                    workspace_root: None,
                },
            )
            .expect("method resolves by position")
            .definitions
            .into_iter()
            .map(|d| d.role.as_str().to_string())
            .collect()
        };

    assert_eq!(
        roles_at(&db, FileId(3), 1, 8),
        vec!["base"],
        "private server function must not inherit the client procedure's &Перед site"
    );
    assert_eq!(
        roles_at(&db, FileId(3), 7, 10),
        vec!["base", "before"],
        "control: exported non-server procedure keeps its &Перед site"
    );

    // Same isolation for conditional methods added by an earlier extension.
    let mut snapshot = (*db.workspace_configs_snapshot()).clone();
    snapshot.closures[2] = vec![1];
    db.set_workspace_configs_snapshot(snapshot);
    db.set_file_text(
        FileId(4),
        "#Если Сервер Тогда\n\
         Процедура Добавленная(А) Экспорт\n\
         КонецПроцедуры\n\
         #Иначе\n\
         Процедура Добавленная(А, Б) Экспорт\n\
         КонецПроцедуры\n\
         Процедура Совпавшая(А, Б) Экспорт\n\
         КонецПроцедуры\n\
         #КонецЕсли\n",
    );
    db.set_file_text(
        FileId(5),
        "#Если Не Сервер Тогда\n\
         &ИзменениеИКонтроль(\"Добавленная\")\n\
         Процедура р_Добавленная(А, Б)\n#Вставка\nА = Б;\n#КонецВставки\nКонецПроцедуры\n\
         &ИзменениеИКонтроль(\"Совпавшая\")\n\
         Процедура р_Совпавшая(А, Б)\n#Вставка\nА = Б;\n#КонецВставки\nКонецПроцедуры\n\
         #КонецЕсли\n",
    );

    assert_eq!(
        roles_at(&db, FileId(4), 1, 10),
        vec!["base"],
        "first conditional added branch must not inherit second branch's &ИзменениеИКонтроль site"
    );
    assert_eq!(
        roles_at(&db, FileId(4), 6, 10),
        vec!["base", "instead"],
        "control: matching conditional added method keeps its &ИзменениеИКонтроль site"
    );
}
