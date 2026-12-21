use bsl_metadata::MdoType;
use hir::{Builders, DefDatabase, HirDatabase, ModuleId, TypeId};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use test_fixture::Fixture;
use vfs::FileId;

fn setup(fixture_text: &str) -> (RootDatabaseImpl, FileId) {
    let fixture = Fixture::parse(fixture_text);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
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
        .expect("fixture must contain /test.bsl");
    let _ = db.module_bodies(ModuleId::new(test_file));
    (db, test_file)
}

fn var_ty(db: &RootDatabaseImpl, file_id: FileId, var_lower: &str) -> Option<TypeId> {
    db.infer(file_id).var_types.get(var_lower).copied()
}

#[test]
fn bare_documenty_yields_manager_collection() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    М = Документы;
    Возврат М;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    assert_eq!(
        var_ty(&db, file_id, "м"),
        Some(db.manager_collection(MdoType::Document)),
        "`Документы` must lower to Ty::ManagerCollection(Document)"
    );
}

#[test]
fn bare_spravochniki_yields_manager_collection() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    С = Справочники;
    Возврат С;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    assert_eq!(
        var_ty(&db, file_id, "с"),
        Some(db.manager_collection(MdoType::Catalog)),
        "`Справочники` must lower to Ty::ManagerCollection(Catalog)"
    );
}

#[test]
fn assignment_does_not_shadow_a_manager_plural() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    Документы = 42;
    М = Документы;
    Возврат М;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    // `Документы = 42` writes to a Global-context property and declares no local, so
    // the read is still the collection; the illegal write is reported separately by
    // `GlobalPropertyNotWritable`.
    assert_eq!(
        var_ty(&db, file_id, "м"),
        Some(db.manager_collection(bsl_metadata::MdoType::Document)),
        "the name still denotes the manager collective"
    );
}

#[test]
fn platform_8_5_queues_and_palette_colors_resolve_and_navigate_to_manager_module() {
    use hir::{InferenceDiagnostic, TypeKernelDb, TypeKind};
    use vfs::VfsPath;

    let tmp = tempfile::tempdir_in(stdx::test_temp::root()).unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Configuration.xml"),
        "<MetaDataObject><Configuration><Properties><Name>Test85</Name></Properties></Configuration></MetaDataObject>",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("Queues/ТестОчередь/Ext")).unwrap();
    std::fs::write(
        root.join("Queues/ТестОчередь.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.22">
  <Queue uuid="27600d4f-f9e3-4d4c-8658-3d594b7b2693">
    <Properties><Name>ТестОчередь</Name></Properties>
    <ChildObjects>
      <Dimension uuid="b73fd54f-9557-42c4-9ca5-807e09d52799">
        <Properties><Name>Раздел</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties>
      </Dimension>
      <Attribute uuid="9cb88086-1528-4213-82eb-64dfb6d1fb26">
        <Properties><Name>ПолезнаяНагрузка</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties>
      </Attribute>
    </ChildObjects>
  </Queue>
</MetaDataObject>"#,
    )
    .unwrap();
    let manager_path = root.join("Queues/ТестОчередь/Ext/ManagerModule.bsl");
    let manager_text = "Функция МойМетод() Экспорт\n    Возврат 42;\nКонецФункции\n";
    std::fs::write(&manager_path, manager_text).unwrap();

    std::fs::create_dir_all(root.join("PaletteColors")).unwrap();
    std::fs::write(
        root.join("PaletteColors/ТестЦвет.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.22">
  <PaletteColor uuid="1695da20-3a84-41c3-b1c0-a4045d39fc6f">
    <Properties><Name>ТестЦвет</Name><Color>#FF0000</Color></Properties>
  </PaletteColor>
</MetaDataObject>"#,
    )
    .unwrap();

    std::fs::create_dir_all(root.join("CommonModules/МодульТеста/Ext")).unwrap();
    let caller_path = root.join("CommonModules/МодульТеста/Ext/Module.bsl");
    let caller_text = r#"Процедура Проверить()
    А = Очереди.ТестОчередь.МойМетод();
    Б = Queues.ТестОчередь.МойМетод();
    Ц1 = ЦветаПалитры.ТестЦвет;
    Ц2 = PaletteColors.ТестЦвет;
    Ц3 = ЦветаПалитры.Синий;
    Ц4 = ЦветаПалитры.НесуществующийЦвет;
КонецПроцедуры
"#;
    std::fs::write(&caller_path, caller_text).unwrap();

    let manager_id = FileId::from_raw(1);
    let caller_id = FileId::from_raw(2);
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    file_set.insert(manager_id, VfsPath::new(manager_path.to_string_lossy().to_string()));
    file_set.insert(caller_id, VfsPath::new(caller_path.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(manager_id, SourceRootId(0));
    db.set_file_source_root(caller_id, SourceRootId(0));
    db.set_file_text(manager_id, manager_text);
    db.set_file_text(caller_id, caller_text);
    db.set_all_config_paths(vec![(None, root.to_path_buf())], None);

    let inferred = db.infer(caller_id);
    assert!(
        matches!(db.lookup_type(inferred.var_types["ц1"]), TypeKind::PlatformObject(f) if f.name == "Цвет"),
        "ЦветаПалитры.ТестЦвет must infer to Цвет, got {:?}",
        db.lookup_type(inferred.var_types["ц1"])
    );
    assert!(
        matches!(db.lookup_type(inferred.var_types["ц2"]), TypeKind::PlatformObject(f) if f.name == "Цвет"),
        "PaletteColors.ТестЦвет must infer to Цвет, got {:?}",
        db.lookup_type(inferred.var_types["ц2"])
    );
    assert!(
        matches!(db.lookup_type(inferred.var_types["ц3"]), TypeKind::PlatformObject(f) if f.name == "Цвет"),
        "ЦветаПалитры.Синий must infer to Цвет, got {:?}",
        db.lookup_type(inferred.var_types["ц3"])
    );

    let unknown_fields: Vec<_> = inferred
        .diagnostics
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => Some(field_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(unknown_fields, vec!["НесуществующийЦвет"]);

    let unknown_methods: Vec<_> = inferred
        .diagnostics
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::UnresolvedMethodCall { method_name, .. } => {
                Some(method_name.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(unknown_methods.is_empty(), "unexpected unknown methods: {unknown_methods:?}");

    let offset = caller_text.find("МойМетод").unwrap() as u32;
    let analysis = ide::Analysis::from_database(db);
    let nav = analysis
        .goto_definition(caller_id, offset)
        .expect("goto_definition must resolve Очереди.ТестОчередь.МойМетод()");
    assert_eq!(nav.file_id, manager_id);
    assert_eq!(nav.name, "МойМетод");
}
