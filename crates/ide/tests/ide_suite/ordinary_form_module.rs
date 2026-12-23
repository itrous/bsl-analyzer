//! A form module whose form is ORDINARY (`<FormType>Ordinary</FormType>` in its
//! descriptor, a binary `Ext/Form.bin` dialog, no `Ext/Form.xml`) is thick-client code
//! of the ordinary application. Managed-form rules do not apply there.

use hir::{DefDatabase, ModuleId};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

fn ordinary_form_module() -> PathBuf {
    designer_fixture_path().join("Catalogs/Справочник1/Forms/ФормаОбычная/Ext/Form/Module.bsl")
}

fn managed_form_module() -> PathBuf {
    designer_fixture_path().join("Catalogs/Справочник1/Forms/ФормаСписка/Ext/Form/Module.bsl")
}

fn setup(disk_path: PathBuf, bsl: &str) -> (RootDatabaseImpl, FileId) {
    assert!(disk_path.exists(), "fixture missing: {}", disk_path.display());
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new(disk_path.to_string_lossy().as_ref()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, bsl);
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    (db, file_id)
}

/// `(code, line)` of every diagnostic, lines 0-based.
fn findings(db: &RootDatabaseImpl, file_id: FileId) -> Vec<(DiagnosticCode, u32)> {
    ide_diagnostics::file_diagnostics(db, file_id, &DiagnosticsConfig::all_enabled())
        .into_iter()
        .map(|d| {
            let start = usize::from(d.range.start());
            let line = CODE[..start].matches('\n').count();
            (d.code, u32::try_from(line).unwrap())
        })
        .collect()
}

fn lines_of(found: &[(DiagnosticCode, u32)], code: DiagnosticCode) -> Vec<u32> {
    found.iter().filter(|(c, _)| *c == code).map(|(_, line)| *line).collect()
}

/// The same text in both forms: directive-less handlers, `ЭтаФорма`, `ПолучитьФорму`,
/// a modal and a synchronous call. Each of these ran in an ordinary form opened in the
/// thick client of 8.3.17.1549 and 8.3.27.2214, in a configuration whose modality and
/// synchronous-call modes are both "do not use" - as in this fixture.
const CODE: &str = "\
Процедура ПередОткрытием(Отказ, СтандартнаяОбработка)
	Заголовок = ЭтаФорма.Заголовок;
	Форма = ПолучитьФорму(\"ФормаВыбора\");
	Предупреждение(\"Проба\", 1);
	ПодключитьРасширениеРаботыСФайлами();
КонецПроцедуры

Процедура НеПривязана(Параметр)
КонецПроцедуры
";

#[test]
fn ordinary_form_module_is_not_held_to_managed_form_rules() {
    let (db, file_id) = setup(ordinary_form_module(), CODE);

    let metadata = db.module_metadata(ModuleId::new(file_id));
    assert!(metadata.is_ordinary_form_module(), "the descriptor says Ordinary");
    let form = metadata.form.as_ref().expect("form metadata from the descriptor");
    assert_eq!(form.name(), "ФормаОбычная");
    assert!(form.is_handler("ПередОткрытием"));
    assert!(!form.is_handler("НеПривязана"));

    let found = findings(&db, file_id);
    for code in [
        DiagnosticCode::CompilationDirectiveLost,
        DiagnosticCode::UsingThisForm,
        DiagnosticCode::GetFormMethod,
        DiagnosticCode::UsingModalWindows,
        DiagnosticCode::UsingSynchronousCalls,
        DiagnosticCode::UnavailableInEnvironment,
    ] {
        assert!(lines_of(&found, code).is_empty(), "{code:?} in an ordinary form: {found:?}");
    }
    // A procedure named after a form event counts as bound, with the event's signature.
    assert!(!lines_of(&found, DiagnosticCode::UnusedParameters).contains(&0), "{found:?}");
    // The fixture has no `Ext/Form/Form.json`, so the dialog's button bindings are unknown
    // and any procedure may be a handler: the unused-method search is off in this module.
    assert!(lines_of(&found, DiagnosticCode::UnusedLocalMethod).is_empty(), "{found:?}");
}

#[test]
fn managed_form_module_keeps_reporting_the_same_code() {
    let (db, file_id) = setup(managed_form_module(), CODE);

    let metadata = db.module_metadata(ModuleId::new(file_id));
    assert!(!metadata.is_ordinary_form_module());
    assert!(metadata.form.as_ref().is_some_and(|form| form.is_managed()));

    let found = findings(&db, file_id);
    assert_eq!(lines_of(&found, DiagnosticCode::CompilationDirectiveLost), vec![0, 7]);
    assert_eq!(lines_of(&found, DiagnosticCode::UsingThisForm), vec![1]);
    assert_eq!(lines_of(&found, DiagnosticCode::GetFormMethod), vec![2]);
    assert_eq!(lines_of(&found, DiagnosticCode::UsingModalWindows), vec![3]);
    // `Предупреждение` is both a modal and a synchronous call.
    assert_eq!(lines_of(&found, DiagnosticCode::UsingSynchronousCalls), vec![3, 4]);
    // `ПередОткрытием` is no event of a managed form: there it is an unbound procedure.
    assert_eq!(lines_of(&found, DiagnosticCode::UnusedLocalMethod), vec![0, 7], "{found:?}");
    assert!(lines_of(&found, DiagnosticCode::UnusedParameters).contains(&0), "{found:?}");
}

/// An ordinary form opens in the thick client of the managed application too, when the
/// configuration allows ordinary forms there. Without a project that setting is not
/// known, so both thick clients count: a call no thick client can make is still
/// reported.
#[test]
fn ordinary_form_module_is_checked_for_the_managed_thick_client() {
    const CALL: &str = "\
Процедура ПередОткрытием(Отказ, СтандартнаяОбработка)
	Доступен = ОсновнойСерверДоступен();
КонецПроцедуры
";
    let (db, file_id) = setup(ordinary_form_module(), CALL);
    assert!(db.module_metadata(ModuleId::new(file_id)).is_ordinary_form_module());

    let unavailable: Vec<String> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnavailableInEnvironment)
            .map(|d| d.message)
            .collect();
    assert_eq!(unavailable.len(), 1, "{unavailable:?}");
    assert!(unavailable[0].contains("ОсновнойСерверДоступен"), "{unavailable:?}");
}

/// `Выполнить`/`Вычислить` in an ordinary form module is not the vulnerability the standard
/// describes: the module runs in the thick client only, and the standard exempts client code.
/// The syntactic `&НаКлиенте` exemption cannot cover this - directives in an ordinary form do
/// not decide where its code runs.
#[test]
fn execute_in_an_ordinary_form_module_is_not_reported() {
    const EXECUTE: &str = "\
Процедура ПередОткрытием(Отказ, СтандартнаяОбработка)
\tТекстКода = \"Заголовок = 1;\";
\tВыполнить(ТекстКода);
\tЗначение = Вычислить(ТекстКода);
КонецПроцедуры
";
    let (db, file_id) = setup(ordinary_form_module(), EXECUTE);
    assert!(db.module_metadata(ModuleId::new(file_id)).is_ordinary_form_module());

    let reported: Vec<String> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::ExecuteExternalCode)
            .map(|d| d.message)
            .collect();
    assert!(reported.is_empty(), "{reported:?}");
}

/// The same text in a MANAGED form module is still reported: a directive-less method there
/// compiles on the server too.
#[test]
fn execute_in_a_managed_form_module_is_still_reported() {
    const EXECUTE: &str = "\
Процедура ПередОткрытием(Отказ, СтандартнаяОбработка)
\tТекстКода = \"Заголовок = 1;\";
\tВыполнить(ТекстКода);
\tЗначение = Вычислить(ТекстКода);
КонецПроцедуры
";
    let (db, file_id) = setup(managed_form_module(), EXECUTE);
    assert!(!db.module_metadata(ModuleId::new(file_id)).is_ordinary_form_module());

    let reported: Vec<String> =
        ide_diagnostics::file_diagnostics(&db, file_id, &DiagnosticsConfig::all_enabled())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::ExecuteExternalCode)
            .map(|d| d.message)
            .collect();
    assert_eq!(reported.len(), 2, "{reported:?}");
}

#[test]
fn ordinary_form_attributes_keep_application_value_types() {
    use hir::{Builders, HirDatabase, MetadataKind, TypeKernelDb, TypeKind};
    let dir = stdx::test_temp::tempdir().unwrap();
    let form_dir = dir.path().join("Catalogs/Справочник1/Forms/ФормаОбычная/Ext/Form");
    std::fs::create_dir_all(&form_dir).unwrap();
    let descriptor = designer_fixture_path().join("Catalogs/Справочник1/Forms/ФормаОбычная.xml");
    std::fs::copy(descriptor, form_dir.parent().unwrap().parent().unwrap().with_extension("xml"))
        .unwrap();
    std::fs::write(
        form_dir.join("Form.json"),
        r#"{"schema":2,"attributes":[
        {"name":"Основной","is_main":true,
         "attr_type":{"Ref":{"mdo_type":"Catalog","name":"Справочник1"}}},
        {"name":"Таблица","attr_type":{"Platform":"ValueTable"}},
        {"name":"Неизвестный"}
    ]}"#,
    )
    .unwrap();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::from(form_dir.join("Module.bsl")));
    let mut db = RootDatabaseImpl::new();
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(
        file_id,
        "Процедура Тест()\n А = Основной;\n Б = Таблица;\n В = Неизвестный;\nКонецПроцедуры",
    );
    db.set_all_config_paths(vec![(None, dir.path().to_path_buf())], None);
    assert!(db.module_metadata(ModuleId::new(file_id)).is_ordinary_form_module());
    let inferred = db.infer(file_id);
    let main = inferred.var_types.get("а").copied().unwrap_or_else(|| db.unknown());
    assert!(
        matches!(db.lookup_type(main), TypeKind::MetadataRef(f) if f.kind == MetadataKind::CatalogObject && f.name.as_str() == "Справочник1"),
        "{:?}",
        db.lookup_type(main)
    );
    let table = inferred.var_types.get("б").copied().unwrap_or_else(|| db.unknown());
    assert!(
        matches!(db.lookup_type(table), TypeKind::ValueTable(_)),
        "{:?}",
        db.lookup_type(table)
    );
    let unknown = inferred.var_types.get("в").copied().unwrap_or_else(|| db.unknown());
    assert_eq!(unknown, db.unknown());
}

#[test]
fn ordinary_form_main_object_attribute_shadows_bare_manager_ref() {
    use hir::ConfigsDatabase;

    let dir = stdx::test_temp::tempdir().unwrap();
    let root = dir.path();
    std::fs::copy(
        designer_fixture_path().join("Configuration.xml"),
        root.join("Configuration.xml"),
    )
    .unwrap();
    let catalog_dir = root.join("Catalogs");
    std::fs::create_dir_all(&catalog_dir).unwrap();
    let catalog_xml =
        std::fs::read_to_string(designer_fixture_path().join("Catalogs/Справочник1.xml"))
            .unwrap()
            .replace("<Name>Реквизит1</Name>", "<Name>Документы</Name>");
    std::fs::write(catalog_dir.join("Справочник1.xml"), catalog_xml).unwrap();
    let form_dir = root.join("Catalogs/Справочник1/Forms/ФормаОбычная/Ext/Form");
    std::fs::create_dir_all(&form_dir).unwrap();
    let descriptor = designer_fixture_path().join("Catalogs/Справочник1/Forms/ФормаОбычная.xml");
    std::fs::copy(descriptor, form_dir.parent().unwrap().parent().unwrap().with_extension("xml"))
        .unwrap();
    std::fs::write(
        form_dir.join("Form.json"),
        r#"{"schema":2,"attributes":[
        {"name":"Основной","is_main":true,
         "attr_type":{"Ref":{"mdo_type":"Catalog","name":"Справочник1"}}}
    ]}"#,
    )
    .unwrap();

    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::from(form_dir.join("Module.bsl")));
    let mut db = RootDatabaseImpl::new();
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(
        file_id,
        "Процедура Тест()\n    Х = Документы.Контрагент;\nКонецПроцедуры\n\
         Процедура АнглИмя()\n    У = Documents.Документ1;\nКонецПроцедуры\n",
    );
    db.set_all_config_paths(vec![(None, root.to_path_buf())], None);
    assert!(db.module_metadata(ModuleId::new(file_id)).is_ordinary_form_module());
    let resolved = db
        .resolve_metadata_object(file_id, bsl_metadata::MdoType::Catalog, "Справочник1")
        .expect("catalog metadata resolves");
    assert!(
        resolved.attributes.iter().any(|a| a.name == "Документы"),
        "expected Документы attribute in {:?}",
        resolved.attributes
    );

    let analysis = ide::Analysis::from_database(db);
    assert!(
        analysis.graph_context_for_method(file_id, "Тест").unwrap().reads.is_empty(),
        "ordinary form main-object attribute must shadow bare manager ref in graph_context"
    );
    assert_eq!(
        analysis.graph_context_for_method(file_id, "АнглИмя").unwrap().reads,
        ["Документ.Документ1"],
        "Russian attribute Документы without name_en must not shadow English Documents"
    );
    let params = ide::NeighborsParams {
        id: "mdo/Document/Контрагент",
        dir: ide::Direction::In,
        depth: 1,
        max_nodes: 50,
        detail: ide::GraphDetail::Names,
        provenance_filter: Vec::new(),
        edge_kind_filter: Vec::new(),
        call_sites: false,
        max_call_sites: 0,
    };
    assert!(
        analysis.graph_neighbors(SourceRootId(0), None, &params).is_err(),
        "ordinary form main-object attribute must not fabricate an mdo node in workspace graph"
    );
}
