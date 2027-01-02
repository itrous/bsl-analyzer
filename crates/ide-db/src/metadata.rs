use std::path::Path;
use std::sync::Arc;

use bsl_metadata::Configuration;

mod config_load;
pub(crate) mod heap_estimate;
pub mod inspection;
mod mdo_index;
mod module_builder;
mod module_path;
mod object_indexes;
mod services;
mod subsystem_lookup;
mod supplemental;

pub use config_load::*;
pub use mdo_index::*;
pub use module_builder::*;
pub use module_path::*;
pub use object_indexes::*;
pub use services::*;
pub use subsystem_lookup::resolve_subsystem_in_root;
pub use supplemental::*;

fn inspection_origin(db: &dyn base_db::SourceDatabase, id: vfs::FileId) -> String {
    inspection_origin_query(db, base_db::FileIdInput::new(db, id))
}

#[salsa::tracked(returns(clone))]
fn inspection_origin_query<'db>(
    db: &'db dyn base_db::SourceDatabase,
    file: base_db::FileIdInput<'db>,
) -> String {
    let id = file.file_id(db);
    let Some(source) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) else {
        return String::new();
    };
    let Some(path) = source.root(db).file_set().path_for_file(&id) else { return String::new() };
    let snapshot = WorkspaceConfigsInput::try_get(db).map(|input| input.snapshot(db));
    inspection_origin_for_path(snapshot.as_deref(), path.as_path())
}

fn inspection_origin_for_path(snapshot: Option<&WorkspaceConfigsSnapshot>, path: &Path) -> String {
    if let Some(snapshot) = snapshot {
        if let Some(index) = snapshot.owner_of_path(path) {
            let (label, configured) = &snapshot.paths[index];
            for root in [configured, &snapshot.canonical_paths[index]] {
                if let Ok(relative) = path.strip_prefix(root) {
                    return format!(
                        "{}:{}",
                        label.as_deref().unwrap_or(""),
                        relative.to_string_lossy()
                    );
                }
            }
        }
    }
    String::new()
}

#[salsa::db]
pub trait MetadataDb: salsa::Database {
    /// The ONE entry point for whole-config loads. Required (no default) and
    /// object-safe on purpose: every reader — including queries that only hold
    /// `&dyn MetadataDb` (`merged_configuration`) or a supertrait object (the
    /// resolver provider) — must dispatch through the implementor, because an
    /// implementor may interpose a cross-database cache (the graph build's
    /// `GraphConfigCache`). A path that calls the free [`load_configuration`]
    /// query directly bypasses that cache and re-runs the internally-parallel
    /// XML load on every fresh batch database — inside the build's worker pool,
    /// where its nested `rayon::scope` can deadlock the build.
    fn load_configuration<'db>(
        &'db self,
        path_input: ConfigurationPathInput<'db>,
    ) -> Arc<Configuration>;
}

#[cfg(test)]
mod tests {
    /// Таблица по словарю: для каждого конвенционного имени файла модуля
    /// верхнерегистровый путь классифицируется как канонический близнец.
    /// Полнота пар сверяется с перечислением словаря, а не с памятью.
    #[test]
    fn every_dictionary_module_name_classifies_case_insensitively() {
        let pairs = [
            ("CommonModules/X/Ext/Module.bsl", true),
            ("Catalogs/X/Ext/ObjectModule.bsl", true),
            ("Catalogs/X/Ext/ManagerModule.bsl", true),
            ("Catalogs/X/Forms/F/Ext/Form/Module.bsl", true),
            ("CommonCommands/C/Ext/CommandModule.bsl", true),
            ("InformationRegisters/X/Ext/RecordSetModule.bsl", true),
            ("Constants/X/Ext/ValueManagerModule.bsl", true),
            ("Ext/SessionModule.bsl", true),
            ("Ext/ExternalConnectionModule.bsl", true),
            ("Ext/ManagedApplicationModule.bsl", true),
            ("Ext/OrdinaryApplicationModule.bsl", true),
            ("Ext/ApplicationModule.bsl", true),
            // Раскладки EDT в дампе конфигуратора нет: плоское имя формы этот
            // классификатор не принимал и не принимает — ни в одном регистре.
            ("Catalogs/X/Forms/F/Ext/FormModule.bsl", false),
        ];
        for &name in bsl_conventions::ConventionalName::ALL {
            let canonical = name.canonical();
            if !canonical.ends_with(".bsl") {
                continue;
            }
            assert!(
                pairs.iter().any(|(p, _)| p.ends_with(canonical)),
                "в таблице нет пары для {canonical}"
            );
        }
        for (path, classified) in pairs {
            let canonical = get_module_type_from_uri(path);
            assert_eq!(canonical.is_some(), classified, "{path}");
            let upper = path.to_ascii_uppercase();
            assert_eq!(get_module_type_from_uri(&upper), canonical, "{upper}");
        }
    }

    /// Имя объекта может совпадать с именем коллекции (`Справочник.Константы`).
    /// Форма пути жёсткая — `<Коллекция>/<Имя>/Ext/<Модуль>.bsl`, поэтому тип
    /// берётся по позиции, а не поиском последнего похожего сегмента: иначе имя
    /// объекта выигрывает у настоящего типа и путь не разбирается вовсе.
    #[test]
    fn object_named_like_a_collection_still_parses() {
        for (path, expected_type, expected_name) in [
            (
                "Catalogs/Constants/Ext/ManagerModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Constants",
            ),
            (
                "Catalogs/Documents/Ext/ManagerModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Documents",
            ),
            (
                "Справочники/Константы/Ext/ManagerModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Константы",
            ),
            (
                "src/cf/Documents/Enums/Ext/ObjectModule.bsl",
                bsl_metadata::MdoType::Document,
                "Enums",
            ),
            // Каталог-предок может называться как коллекция (типичный случай —
            // `C:\Users\...\Documents`), и у пути без `Ext` он стоит ровно там, где
            // при наличии `Ext` стоит настоящая коллекция.
            (
                "/home/Documents/Catalogs/Товары/ManagerModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Товары",
            ),
            (
                r"C:\Users\Alice\Documents\Catalogs\Товары\ManagerModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Товары",
            ),
            // Сегмент `Ext` не обязателен — так выглядят фикстуры и часть выгрузок.
            ("/Catalogs/Constants/ManagerModule.bsl", bsl_metadata::MdoType::Catalog, "Constants"),
            ("/Documents/Enums/ObjectModule.bsl", bsl_metadata::MdoType::Document, "Enums"),
            // Контроль: обычное имя разбирался и раньше.
            ("Catalogs/Товары/Ext/ManagerModule.bsl", bsl_metadata::MdoType::Catalog, "Товары"),
        ] {
            let info =
                super::parse_module_path(path).unwrap_or_else(|| panic!("{path} must parse"));
            assert_eq!(info.mdo_type, Some(expected_type), "{path}");
            assert_eq!(info.name.as_deref(), Some(expected_name), "{path}");
        }
    }

    use super::*;

    #[test]
    fn stem_name_divergence_is_case_insensitive() {
        // Equal names — including a case-only difference, since BSL folds — do not diverge.
        assert!(!stem_name_diverges("Роль1", "Роль1"));
        assert!(!stem_name_diverges("роль1", "Роль1"));
        assert!(!stem_name_diverges("HTTPService", "httpservice"));
        // A genuine stem-vs-<Name> mismatch diverges.
        assert!(stem_name_diverges("Роль1", "Роль2"));
        assert!(stem_name_diverges("Справочник1", "Справочник2"));
    }

    #[salsa::db]
    #[derive(Default, Clone)]
    struct TestDatabase {
        storage: salsa::Storage<Self>,
    }

    #[salsa::db]
    impl salsa::Database for TestDatabase {}

    #[salsa::db]
    impl MetadataDb for TestDatabase {
        fn load_configuration<'db>(
            &'db self,
            path_input: ConfigurationPathInput<'db>,
        ) -> Arc<Configuration> {
            load_configuration(self, path_input)
        }
    }

    /// Владелец сервисного модуля ищется по той же форме пути, что и тип. Иначе
    /// каталог-предок с именем коллекции уводит поиск на чужое имя, и модуль
    /// остаётся с типом, но без метаданных.
    #[test]
    fn a_service_module_owner_follows_the_same_path_shape() {
        let root = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        let config = bsl_metadata::load_from_directory(&root).expect("fixture must load");

        let http = build_module_metadata(
            std::path::Path::new("/tmp/HTTPServices/work/HTTPServices/HTTPСервис1/Ext/Module.bsl"),
            Some(&config),
        );
        assert_eq!(http.module_type, bsl_metadata::ModuleType::HTTPServiceModule);
        assert!(http.http_service.is_some(), "the service next to the module owns it");

        let web = build_module_metadata(
            std::path::Path::new("/tmp/WebServices/work/WebServices/WebСервис1/Ext/Module.bsl"),
            Some(&config),
        );
        assert_eq!(web.module_type, bsl_metadata::ModuleType::WebServiceModule);
        assert!(web.web_service.is_some());

        // Контроль: обычный путь без каталога-двойника работал и раньше.
        let plain = build_module_metadata(
            &root.join("HTTPServices/HTTPСервис1/Ext/Module.bsl"),
            Some(&config),
        );
        assert!(plain.http_service.is_some());
    }

    /// Владелец командного модуля — сама команда: общая — по своему uuid,
    /// объектная — по своему; ни та, ни другая не берёт запись родителя, а
    /// отсутствие или битость uuid оставляет команду неопознанной (nil), не
    /// теряя её вовсе.
    #[test]
    fn command_module_loads_the_command_itself() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();

        let write_command = |collection: &str, name: &str, uuid_attr: &str, element: &str| {
            let module_dir = root.join(collection).join(name).join("Ext");
            std::fs::create_dir_all(&module_dir).unwrap();
            std::fs::write(module_dir.join("CommandModule.bsl"), "").unwrap();
            let uuid_attr =
                if uuid_attr.is_empty() { String::new() } else { format!(" uuid=\"{uuid_attr}\"") };
            std::fs::write(
                root.join(collection).join(format!("{name}.xml")),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <{element}{uuid_attr}>
        <Properties>
            <Name>{name}</Name>
        </Properties>
    </{element}>
</MetaDataObject>"#
                ),
            )
            .unwrap();
        };

        write_command(
            "CommonCommands",
            "АвтономнаяРабота",
            "5e0d0000-0000-4000-8000-000000000021",
            "CommonCommand",
        );
        write_command(
            "Catalogs/Товары/Commands",
            "ДобавитьРеквизит",
            "5e0d0000-0000-4000-8000-000000000022",
            "Command",
        );
        write_command("Catalogs/Товары/Commands", "БезUuid", "", "Command");
        write_command("Catalogs/Товары/Commands", "БитыйUuid", "не-uuid", "Command");

        let config = bsl_metadata::Configuration::new("Test");

        let common = build_module_metadata(
            &root.join("CommonCommands/АвтономнаяРабота/Ext/CommandModule.bsl"),
            Some(&config),
        );
        assert_eq!(common.module_type, bsl_metadata::ModuleType::CommandModule);
        let common = common.command.expect("the common command owns its module");
        assert_eq!(common.name(), "АвтономнаяРабота");
        assert_eq!(common.uuid().to_string(), "5e0d0000-0000-4000-8000-000000000021");

        let object = build_module_metadata(
            &root.join("Catalogs/Товары/Commands/ДобавитьРеквизит/Ext/CommandModule.bsl"),
            Some(&config),
        );
        let object = object.command.expect("the object command owns its module");
        assert_eq!(object.name(), "ДобавитьРеквизит");
        assert_eq!(object.uuid().to_string(), "5e0d0000-0000-4000-8000-000000000022");

        for name in ["БезUuid", "БитыйUuid"] {
            let metadata = build_module_metadata(
                &root.join(format!("Catalogs/Товары/Commands/{name}/Ext/CommandModule.bsl")),
                Some(&config),
            );
            let command = metadata.command.unwrap_or_else(|| panic!("{name}: command kept"));
            assert!(command.uuid().is_nil(), "{name}: uuid degrades to nil");
        }

        // Ни общая, ни объектная команда не приписана родительскому объекту:
        // у модуля команды нет mdo, как у формы нет родителя в цепочке владельца.
        let common = build_module_metadata(
            &root.join("CommonCommands/АвтономнаяРабота/Ext/CommandModule.bsl"),
            Some(&config),
        );
        assert!(common.mdo.is_none(), "a command module is not attributed to a parent");
    }

    /// Классификация без загрузки владельца бесполезна: диагностики, ради которых
    /// тип и понадобился, читают метаданные константы.
    #[test]
    fn value_manager_module_loads_its_constant() {
        let mut config = bsl_metadata::Configuration::new("Test");
        config.add_metadata_object(bsl_metadata::MetadataObject::new(
            bsl_metadata::MdoType::Constant,
            "СтрокаКонст",
        ));

        let metadata = build_module_metadata(
            std::path::Path::new("Constants/СтрокаКонст/Ext/ValueManagerModule.bsl"),
            Some(&config),
        );

        assert_eq!(metadata.module_type, bsl_metadata::ModuleType::ValueManagerModule);
        assert!(metadata.mdo.is_some(), "the constant owns this module");
    }

    /// То же и для русского написания каталога общих модулей: тип есть, а поиск
    /// владельца шёл своим обходом и знал только английское имя.
    #[test]
    fn a_russian_common_module_directory_loads_its_metadata() {
        let root = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        let config = bsl_metadata::load_from_directory(&root).expect("fixture must load");

        for dir in ["CommonModules", "ОбщиеМодули"] {
            let path = root.join(dir).join("КлиентскийОбщийМодуль/Ext/Module.bsl");
            let metadata = build_module_metadata(&path, Some(&config));
            assert_eq!(metadata.module_type, bsl_metadata::ModuleType::CommonModule, "{dir}");
            assert!(metadata.common_module.is_some(), "{dir}: module metadata");
            assert!(metadata.execution_context.is_some(), "{dir}: execution context");
        }
    }

    #[test]
    fn test_load_configuration_caching() {
        let db = TestDatabase::default();

        let path =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer").to_string();
        let path_input = ConfigurationPathInput::new(&db, path, 0);

        let config1 = db.load_configuration(path_input);
        let config2 = db.load_configuration(path_input);

        assert!(Arc::ptr_eq(&config1, &config2), "Salsa should cache configuration");

        assert!(!config1.common_modules().is_empty(), "Should load common modules");
    }

    #[test]
    fn test_load_configuration_different_paths() {
        let db = TestDatabase::default();

        let input1 = ConfigurationPathInput::new(&db, "/path/to/config1".to_string(), 0);
        let input2 = ConfigurationPathInput::new(&db, "/path/to/config2".to_string(), 0);

        assert_ne!(input1, input2, "Different paths should create different inputs");
    }

    #[test]
    fn load_configuration_records_configured_root_spelling_in_subsystem_source_roots() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let cf = dir.path().join("cf");
        std::fs::create_dir_all(cf.join("Subsystems")).unwrap();
        std::fs::write(cf.join("Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::write(
            cf.join("Subsystems/Sales.xml"),
            r#"<MetaDataObject><Subsystem uuid="00000000-0000-0000-0000-000000000094"><Properties><Name>Sales</Name><Content/></Properties></Subsystem></MetaDataObject>"#,
        )
        .unwrap();

        for configured in [dir.path().join("sub/../cf"), dir.path().join("./cf")] {
            let db = TestDatabase::default();
            let _configs = WorkspaceConfigsInput::new(
                &db,
                Arc::new(WorkspaceConfigsSnapshot::from_paths(vec![(None, configured.clone())])),
            );
            let input = intern_configuration_path(&db, &configured.to_string_lossy(), 0);
            let config = db.load_configuration(input);
            let sales = config.subsystems().iter().find(|s| s.name() == "Sales").unwrap();
            assert_eq!(sales.source_roots, vec![configured.to_string_lossy().into_owned()]);
        }
    }

    #[test]
    fn intern_configuration_path_collapses_separator_variants() {
        let db = TestDatabase::default();
        let backslash = intern_configuration_path(&db, r"C:\foo\bar", 0);
        let forward = intern_configuration_path(&db, "C:/foo/bar", 0);
        assert_eq!(
            backslash, forward,
            "backslash and forward-slash paths must intern as the same Salsa key",
        );
    }

    #[cfg(windows)]
    #[test]
    fn intern_configuration_path_is_case_insensitive_on_windows() {
        let db = TestDatabase::default();
        let upper = intern_configuration_path(&db, r"C:\Foo\Bar", 0);
        let lower = intern_configuration_path(&db, r"c:\foo\bar", 0);
        assert_eq!(upper, lower);
    }

    #[cfg(windows)]
    #[test]
    fn intern_configuration_path_strips_extended_prefix_on_windows() {
        let db = TestDatabase::default();
        let extended = intern_configuration_path(&db, r"\\?\C:\foo\bar", 0);
        let plain = intern_configuration_path(&db, r"C:\foo\bar", 0);
        assert_eq!(extended, plain);
    }

    #[cfg(not(windows))]
    #[test]
    fn intern_configuration_path_preserves_case_on_posix() {
        let db = TestDatabase::default();
        let upper = intern_configuration_path(&db, "/Foo/Bar", 0);
        let lower = intern_configuration_path(&db, "/foo/bar", 0);
        assert_ne!(upper, lower, "POSIX file systems are case-sensitive");
    }

    #[test]
    fn test_find_metadata_object() {
        let db = TestDatabase::default();

        let path =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer").to_string();
        let path_input = ConfigurationPathInput::new(&db, path, 0);

        let catalog =
            find_metadata_object(&db, path_input, bsl_metadata::MdoType::Catalog, "Справочник1");
        assert!(catalog.is_some(), "Should find Справочник1");
        assert_eq!(catalog.unwrap().name, "Справочник1");

        let not_found =
            find_metadata_object(&db, path_input, bsl_metadata::MdoType::Catalog, "NonExistent");
        assert!(not_found.is_none(), "Should not find non-existent object");
    }

    #[test]
    fn test_get_module_type_command_module() {
        let uri = "Catalogs/Справочник1/Commands/Команда1/Ext/CommandModule.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommandModule));
    }

    #[test]
    fn test_get_module_type_common_command_module() {
        let uri = "CommonCommands/АвтономнаяРабота/Ext/CommandModule.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommandModule));

        let uri = "src/cf/CommonCommands/АвтономнаяРабота/Ext/CommandModule.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommandModule));

        let uri = "ОбщиеКоманды/ВыполнитьДействие/Ext/CommandModule.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommandModule));
    }

    #[test]
    fn test_get_module_type_common_module() {
        let uri = "CommonModules/ГлобальныйМодуль/Ext/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommonModule));

        let uri = "/home/user/project/src/cf/CommonModules/ГлобальныйМодуль/Ext/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommonModule));
    }

    #[test]
    fn test_get_module_type_form_module() {
        let uri = "Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));

        let uri = "/home/user/project/src/cf/BusinessProcesses/Исполнение/Forms/ВводОписанияЗадачиИсполнителя/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));
    }

    #[test]
    fn get_module_type_handles_windows_backslash_paths() {
        // The LSP feeds native Windows paths (backslash separators); classification
        // must still recognize a form module, otherwise its metadata is never loaded
        // and form-self members (`Команды`, `Элементы`) become UnresolvedMethodCall.
        let uri = r"C:\work\erp\src\cf\Documents\ЭтапПроизводства2_2\Forms\Диспетчирование\Ext\Form\Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));

        let uri = r"C:\work\erp\src\cf\CommonModules\ГлобальныйМодуль\Ext\Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::CommonModule));

        // Mixed separators (drive prefix backslash, rest forward) must also work.
        let uri =
            r"C:\work/erp/src/cf/Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));
    }

    #[test]
    fn test_get_module_type_common_form_module() {
        let uri = "CommonForms/ТестоваяФорма/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));

        let uri = "/home/user/project/src/cf/CommonForms/ТестоваяФорма/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));

        let uri = "ОбщиеФормы/ТестоваяФорма/Ext/Form/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::FormModule));

        let uri = "CommonForms/ТестоваяФорма/Ext/Module.bsl";
        assert_eq!(get_module_type_from_uri(uri), None);
    }

    #[test]
    fn test_build_module_metadata_loads_common_form_without_configuration() {
        let fixture_root = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        let bsl_path = fixture_root.join("CommonForms/ТестоваяФорма/Ext/Form/Module.bsl");

        let metadata = build_module_metadata(&bsl_path, None);

        assert_eq!(metadata.module_type, bsl_metadata::ModuleType::FormModule);
        let form = metadata.form.as_ref().expect("common form metadata should be loaded");
        assert_eq!(form.name(), "ТестоваяФорма");
        assert!(form.is_ordinary());
        assert!(!form.ordinary_dialog_known());
        assert!(form.is_handler("ПередОткрытием"));
        assert!(!form.is_handler("ПриСозданииНаСервере"));
    }

    #[test]
    fn test_build_module_metadata_populates_integration_service() {
        let fixture_root = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        let config = bsl_metadata::load_from_directory(&fixture_root).unwrap();

        let bsl_path = fixture_root.join("IntegrationServices/ОбменСообщениями/Ext/Module.bsl");
        let metadata = build_module_metadata(&bsl_path, Some(&config));

        assert_eq!(metadata.module_type, bsl_metadata::ModuleType::IntegrationServiceModule);
        let service =
            metadata.integration_service.as_ref().expect("integration service should be populated");
        let handlers: Vec<_> = service.receive_handlers().collect();
        assert_eq!(handlers, vec!["ОбработатьСообщениеОбычныйПриоритет"]);
    }

    #[test]
    fn test_build_module_metadata_populates_common_module_from_absolute_path() {
        // The config stores common-module `uri` relative to the config root, but analysis
        // passes an absolute path. Resolution must still find the module (by name segment),
        // otherwise every common-module metadata diagnostic stays silent.
        let fixture_root = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        let config = bsl_metadata::load_from_directory(&fixture_root).unwrap();

        let bsl_path = fixture_root.join("CommonModules/КлиентскийОбщийМодуль/Ext/Module.bsl");
        let metadata = build_module_metadata(&bsl_path, Some(&config));

        assert_eq!(metadata.module_type, bsl_metadata::ModuleType::CommonModule);
        use bsl_metadata::traits::MdObject;
        let cm = metadata.common_module.as_ref().expect("common module should be populated");
        assert_eq!(cm.name(), "КлиентскийОбщийМодуль");
        assert!(cm.is_client_managed_application(), "client flag must be parsed through");
        assert!(metadata.execution_context.is_some(), "execution context must be derived");
    }

    #[test]
    fn test_get_module_type_object_module() {
        let uri = "Catalogs/Номенклатура/Ext/ObjectModule.bsl";
        assert_eq!(get_module_type_from_uri(uri), Some(bsl_metadata::ModuleType::ObjectModule));
    }

    #[test]
    fn test_get_module_type_unknown() {
        let uri = "SomeRandomPath/File.bsl";
        assert_eq!(get_module_type_from_uri(uri), None);
    }

    #[test]
    fn test_get_module_type_managed_application_module() {
        let uri = "Ext/ManagedApplicationModule.bsl";
        assert_eq!(
            get_module_type_from_uri(uri),
            Some(bsl_metadata::ModuleType::ManagedApplicationModule)
        );

        let uri = "Configuration/Ext/ManagedApplicationModule.bsl";
        assert_eq!(
            get_module_type_from_uri(uri),
            Some(bsl_metadata::ModuleType::ManagedApplicationModule)
        );
    }

    #[test]
    fn test_get_module_type_application_family() {
        assert_eq!(
            get_module_type_from_uri("Ext/SessionModule.bsl"),
            Some(bsl_metadata::ModuleType::SessionModule)
        );
        assert_eq!(
            get_module_type_from_uri("Configuration/Ext/SessionModule.bsl"),
            Some(bsl_metadata::ModuleType::SessionModule)
        );
        assert_eq!(
            get_module_type_from_uri("Ext/OrdinaryApplicationModule.bsl"),
            Some(bsl_metadata::ModuleType::OrdinaryApplicationModule)
        );
        assert_eq!(
            get_module_type_from_uri("Ext/ExternalConnectionModule.bsl"),
            Some(bsl_metadata::ModuleType::ExternalConnectionModule)
        );
        // A common module's Ext/Module.bsl must NOT be swallowed by the Ext arm.
        assert_eq!(
            get_module_type_from_uri("CommonModules/Foo/Ext/Module.bsl"),
            Some(bsl_metadata::ModuleType::CommonModule)
        );
    }

    #[test]
    fn test_parse_module_path_simple() {
        let info = parse_module_path("Catalogs/Справочник1/Ext/ObjectModule.bsl").unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::Catalog));
        assert_eq!(info.name.as_deref(), Some("Справочник1"));
        assert_eq!(info.module_type, bsl_metadata::ModuleType::ObjectModule);
    }

    /// Два ответа об одном пути обязаны совпадать. Раньше это были два независимых
    /// обхода, и расходились они в обе стороны: общий модуль без `Ext` разбирался,
    /// но тип не получал, а обычный файл вне выгрузки тип получал ни за что.
    #[test]
    fn the_two_answers_about_one_path_agree() {
        for path in [
            "CommonModules/Общий/Module.bsl",
            "/CommonModules/Общий/Ext/Module.bsl",
            "Catalogs/Товары/ObjectModule.bsl",
            "src/cf/Catalogs/Товары/Ext/ManagerModule.bsl",
            "src/cf/InformationRegisters/Р/Ext/RecordSetModule.bsl",
            r"C:\src\cf\Documents\ПКО\Ext\ObjectModule.bsl",
            "/home/Documents/Catalogs/Товары/ManagerModule.bsl",
        ] {
            let info = parse_module_path(path).unwrap_or_else(|| panic!("{path} must parse"));
            assert_ne!(info.module_type, bsl_metadata::ModuleType::Unknown, "{path}");
            assert_eq!(
                get_module_type_from_uri(path),
                Some(info.module_type),
                "the two classifiers disagree on {path}"
            );
        }

        // Ни один из ответов не выдаётся файлу вне выгрузки: имя файла само по себе
        // формы не доказывает.
        for path in ["tmp/generated/ObjectModule.bsl", "ObjectModule.bsl", "a/ManagerModule.bsl"] {
            assert!(parse_module_path(path).is_none(), "{path}");
            assert_eq!(get_module_type_from_uri(path), None, "{path}");
        }

        // Имя файла обязано подходить коллекции: сосед по каталогу чужой тип не
        // наследует.
        for path in [
            "CommonModules/Общий/ObjectModule.bsl",
            "HTTPServices/API/ManagerModule.bsl",
            "WebServices/В/RecordSetModule.bsl",
            "IntegrationServices/И/ObjectModule.bsl",
            "Catalogs/Товары/Ext/ValueManagerModule.bsl",
        ] {
            assert_eq!(get_module_type_from_uri(path), None, "{path}");
        }

        // Обе записи каталога общих модулей, как в индексе модулей.
        for path in ["ОбщиеМодули/Общий/Ext/Module.bsl", "CommonModules/Общий/Ext/Module.bsl"]
        {
            assert_eq!(
                get_module_type_from_uri(path),
                Some(bsl_metadata::ModuleType::CommonModule),
                "{path}"
            );
            assert_eq!(
                parse_module_path(path).unwrap().module_type,
                bsl_metadata::ModuleType::CommonModule,
                "{path}"
            );
        }

        // Модуль менеджера значения есть только у константы, и тип у него свой.
        assert_eq!(
            get_module_type_from_uri("Constants/Условие/Ext/ValueManagerModule.bsl"),
            Some(bsl_metadata::ModuleType::ValueManagerModule)
        );
        assert_eq!(
            parse_module_path("Constants/Условие/Ext/ValueManagerModule.bsl").unwrap().module_type,
            bsl_metadata::ModuleType::ValueManagerModule
        );

        // Модуль набора записей есть только у регистров — тот же список, по
        // которому владельца ищет `build_module_metadata`. Правило одно для обеих
        // веток: и для распознанной коллекции, и для неизвестной.
        assert_eq!(
            get_module_type_from_uri("InformationRegisters/Р/Ext/RecordSetModule.bsl"),
            Some(bsl_metadata::ModuleType::RecordSetModule)
        );
        assert_eq!(get_module_type_from_uri("Catalogs/Товары/Ext/RecordSetModule.bsl"), None);

        // Но набор записей есть не только у регистров: платформа даёт его восьми
        // видам, и четыре из них — последовательности, перерасчёты, таблицы и кубы
        // внешних источников — в `MdoType` отсутствуют. Про такую коллекцию
        // известна только форма пути, и ею же приходится обходиться: любое
        // написание, любая вложенность.
        for path in [
            "Sequences/Очередность/Ext/RecordSetModule.bsl",
            "Последовательности/Очередность/Ext/RecordSetModule.bsl",
            "CalculationRegisters/Р/Recalculations/П/Ext/RecordSetModule.bsl",
            "РегистрыРасчёта/Р/Перерасчёты/П/Ext/RecordSetModule.bsl",
            "ExternalDataSources/И/Tables/Т/Ext/RecordSetModule.bsl",
            "ExternalDataSources/И/Cubes/К/Ext/RecordSetModule.bsl",
        ] {
            assert_eq!(
                get_module_type_from_uri(path),
                Some(bsl_metadata::ModuleType::RecordSetModule),
                "{path}"
            );
        }

        // Оборотная сторона той же неопределённости, названная прямо: `Ext` плюс имя
        // файла — это всё свидетельство, поэтому нераспознанная коллекция получит
        // тип и там, где владельцем не является. Цена ошибок несимметрична: лишний
        // тип у пути, которого в выгрузке не бывает, безвреден, а потеря типа у
        // настоящего модуля тиха и уже случалась трижды.
        assert_eq!(
            get_module_type_from_uri("SettingsStorages/Х/Ext/RecordSetModule.bsl"),
            Some(bsl_metadata::ModuleType::RecordSetModule),
            "declared limitation: shape is the only evidence for an unknown collection"
        );

        // Каталог выгрузки — не имя из кода: написание через `ё` называет ту же
        // коллекцию, поэтому регистр расчёта распознаётся в обеих записях и его
        // набор записей не проваливается в резервную ветку.
        for dir in ["РегистрыРасчета", "РегистрыРасчёта", "CalculationRegisters"]
        {
            let path = format!("src/cf/{dir}/Р/Ext/RecordSetModule.bsl");
            assert_eq!(
                get_module_type_from_uri(&path),
                Some(bsl_metadata::ModuleType::RecordSetModule),
                "{path}"
            );
            assert_eq!(
                parse_module_path(&path).and_then(|i| i.mdo_type),
                Some(bsl_metadata::MdoType::CalculationRegister),
                "{path}"
            );
        }

        // Имя модуля команды сравнивается целиком: сосед с похожим окончанием
        // командным модулем не становится.
        assert_eq!(
            get_module_type_from_uri("Catalogs/Товары/Commands/К/Ext/CommandModule.bsl"),
            Some(bsl_metadata::ModuleType::CommandModule)
        );
        assert_eq!(
            get_module_type_from_uri("Catalogs/Товары/Commands/К/Ext/NotACommandModule.bsl"),
            None
        );

        // Коллекция, которой нет в `MdoType`, всё ещё держит модули своего вида —
        // форму в этом случае доказывает служебный уровень, и его написание
        // спецификация сверяет без учёта регистра.
        for path in [
            "src/cf/SettingsStorages/Х/Ext/ManagerModule.bsl",
            "src/cf/SettingsStorages/Х/ext/ManagerModule.bsl",
        ] {
            assert_eq!(
                get_module_type_from_uri(path),
                Some(bsl_metadata::ModuleType::ManagerModule),
                "{path}: an unknown collection still holds a manager module"
            );
        }
        assert_eq!(
            get_module_type_from_uri("src/cf/SettingsStorages/Х/Ext/ManagerModule.bsl"),
            Some(bsl_metadata::ModuleType::ManagerModule),
            "an unknown collection still holds a manager module"
        );
        assert!(parse_module_path("src/cf/SettingsStorages/Х/Ext/ManagerModule.bsl").is_none());

        // Служебные коллекции классифицируются, но владельца этой формы не имеют.
        for (path, expected) in [
            ("src/cf/HTTPServices/API/Ext/Module.bsl", bsl_metadata::ModuleType::HTTPServiceModule),
            ("src/cf/WebServices/В/Ext/Module.bsl", bsl_metadata::ModuleType::WebServiceModule),
            (
                "src/cf/Catalogs/Товары/Commands/К/Ext/CommandModule.bsl",
                bsl_metadata::ModuleType::CommandModule,
            ),
            (
                "src/cf/CommonCommands/К/Ext/CommandModule.bsl",
                bsl_metadata::ModuleType::CommandModule,
            ),
        ] {
            assert_eq!(get_module_type_from_uri(path), Some(expected), "{path}");
            assert!(parse_module_path(path).is_none(), "{path} has no mdo owner");
        }
    }

    /// Кратчайшая форма: относительный путь без служебного `Ext` и без префикса.
    /// Спецификация пути объявляет её допустимой, и отдельная проверка минимальной
    /// длины у вызывающего отсекала её до разбора.
    #[test]
    fn test_parse_module_path_relative_without_service_level() {
        for (path, expected_type, expected_name, expected_module) in [
            (
                "Catalogs/Товары/ObjectModule.bsl",
                bsl_metadata::MdoType::Catalog,
                "Товары",
                bsl_metadata::ModuleType::ObjectModule,
            ),
            (
                "Documents/ПКО/ManagerModule.bsl",
                bsl_metadata::MdoType::Document,
                "ПКО",
                bsl_metadata::ModuleType::ManagerModule,
            ),
        ] {
            let info = parse_module_path(path).unwrap_or_else(|| panic!("{path} must parse"));
            assert_eq!(info.mdo_type, Some(expected_type), "{path}");
            assert_eq!(info.name.as_deref(), Some(expected_name), "{path}");
            assert_eq!(info.module_type, expected_module, "{path}");
            assert_eq!(get_module_type_from_uri(path), Some(expected_module), "{path}");
        }
    }

    #[test]
    fn test_parse_module_path_with_prefix() {
        let info = parse_module_path("./src/cf/Catalogs/ДействияСогласования/Ext/ObjectModule.bsl")
            .unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::Catalog));
        assert_eq!(info.name.as_deref(), Some("ДействияСогласования"));
        assert_eq!(info.module_type, bsl_metadata::ModuleType::ObjectModule);
    }

    #[test]
    fn test_parse_module_path_with_absolute_documents_prefix() {
        let info = parse_module_path(
            "/Users/test/Documents/git/project/Catalogs/Справочник1/Ext/ObjectModule.bsl",
        )
        .unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::Catalog));
        assert_eq!(info.name.as_deref(), Some("Справочник1"));
        assert_eq!(info.module_type, bsl_metadata::ModuleType::ObjectModule);
    }

    #[test]
    fn test_parse_module_path_document() {
        let info =
            parse_module_path("src/cf/Documents/ПриходнаяНакладная/Ext/ObjectModule.bsl").unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::Document));
        assert_eq!(info.name.as_deref(), Some("ПриходнаяНакладная"));
    }

    #[test]
    fn test_edt_ext_named_object_and_nested_tables_module_types() {
        assert_eq!(
            get_module_type_from_uri("/project/src/CommonModules/Ext/Module.bsl"),
            Some(bsl_metadata::ModuleType::CommonModule)
        );
        assert_eq!(
            get_module_type_from_uri("/project/src/HTTPServices/Ext/Module.bsl"),
            Some(bsl_metadata::ModuleType::HTTPServiceModule)
        );
        assert_eq!(
            get_module_type_from_uri(
                "/project/src/ExternalDataSources/Db/Tables/Tbl/RecordSetModule.bsl"
            ),
            Some(bsl_metadata::ModuleType::RecordSetModule)
        );
        assert_eq!(
            get_module_type_from_uri("/project/tools/Tables/Fixture/RecordSetModule.bsl"),
            None
        );

        let parsed = parse_module_path("/project/src/CommonModules/Ext/Module.bsl").unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Ext"));
        assert_eq!(parsed.module_type, bsl_metadata::ModuleType::CommonModule);

        // An unrelated collection ancestor (`Catalogs`) must NOT swallow EDT `CommonModules/Ext/Module.bsl`.
        let under_catalogs = "/project/Catalogs/CommonModules/Ext/Module.bsl";
        assert_eq!(
            get_module_type_from_uri(under_catalogs),
            Some(bsl_metadata::ModuleType::CommonModule)
        );
        let parsed_under_catalogs = parse_module_path(under_catalogs).unwrap();
        assert_eq!(parsed_under_catalogs.name.as_deref(), Some("Ext"));
        assert_eq!(parsed_under_catalogs.module_type, bsl_metadata::ModuleType::CommonModule);

        // Non-module collection ancestor (`PaletteColors`) must NOT block EDT `Catalogs/Ext/ObjectModule.bsl`.
        let under_palette = "/ws/PaletteColors/Catalogs/Ext/ObjectModule.bsl";
        let parsed_palette = parse_module_path(under_palette).unwrap();
        assert_eq!(parsed_palette.mdo_type, Some(bsl_metadata::MdoType::Catalog));
        assert_eq!(parsed_palette.name.as_deref(), Some("Ext"));
        assert_eq!(parsed_palette.module_type, bsl_metadata::ModuleType::ObjectModule);

        // Designer `ё` spelling (`РегистрыРасчёта`) stays Designer.
        let calc_yo = "/cf/РегистрыРасчёта/Справочники/Ext/RecordSetModule.bsl";
        assert_eq!(
            get_module_type_from_uri(calc_yo),
            Some(bsl_metadata::ModuleType::RecordSetModule)
        );
        assert_eq!(parse_module_path(calc_yo).unwrap().name.as_deref(), Some("Справочники"));

        // An EDT form module must never pick up a neighboring Designer `Forms/Form.xml`.
        let dir = stdx::test_temp::tempdir().unwrap();
        let forms_dir = dir.path().join("Catalogs/P/Forms");
        std::fs::create_dir_all(forms_dir.join("Card")).unwrap();
        let card_bsl = forms_dir.join("Card/Module.bsl");
        std::fs::write(&card_bsl, "").unwrap();
        std::fs::write(
            forms_dir.join("Form.xml"),
            r#"<MetaDataObject><Form uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Form</Name></Properties></Form></MetaDataObject>"#,
        )
        .unwrap();
        assert!(load_form_from_path(&card_bsl).is_none());
    }

    #[test]
    fn test_parse_module_path_register() {
        let info = parse_module_path(
            "src/cf/InformationRegisters/НастройкиОбмена/Ext/RecordSetModule.bsl",
        )
        .unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::InformationRegister));
        assert_eq!(info.name.as_deref(), Some("НастройкиОбмена"));
        assert_eq!(info.module_type, bsl_metadata::ModuleType::RecordSetModule);
    }

    #[test]
    fn test_parse_module_path_data_processor() {
        let info = parse_module_path("DataProcessors/ЗагрузкаДанных/Ext/ObjectModule.bsl").unwrap();
        assert_eq!(info.mdo_type, Some(bsl_metadata::MdoType::DataProcessor));
        assert_eq!(info.name.as_deref(), Some("ЗагрузкаДанных"));
    }
}
