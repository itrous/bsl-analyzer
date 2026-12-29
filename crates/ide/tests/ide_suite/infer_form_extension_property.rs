//! A property the main attribute's extension adds to a managed form (`ПриЗаписиПерепроводить`
//! of a document form) belongs to `ЭтотОбъект` exactly as it belongs to the bare name.

use hir::execution_env::{EnvFlags, EnvOptions};
use hir::{HirDatabase, InferenceDiagnostic, TypeKernelDb, TypeKind};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use tempfile::TempDir;
use vfs::{FileId, FileSet, VfsPath};

const FILE: FileId = FileId(0);
const CATALOG_FORM: &str = "Catalogs/Справочник1/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
const DOCUMENT_FORM: &str = "Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl";
const REPORT_FORM: &str = "Reports/ТестовыйОтчёт/Forms/Форма/Ext/Form/Module.bsl";

fn setup(module: &str, statements: &str) -> RootDatabaseImpl {
    let root =
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let mut db = RootDatabaseImpl::new();
    let mut files = FileSet::default();
    files.insert(FILE, VfsPath::new(root.join(module).to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(FILE, SourceRootId(0));
    db.set_file_text(
        FILE,
        &format!("&НаСервере\nПроцедура Тест()\n{statements}\nКонецПроцедуры\n"),
    );
    db.set_all_config_paths(vec![(None, root)], None);
    db
}

fn is_boolean(module: &str, expression: &str) -> bool {
    let db = setup(module, &format!("    Значение = {expression};"));
    let inferred = db.infer(FILE);
    inferred
        .var_types
        .get("значение")
        .is_some_and(|ty| matches!(db.lookup_type(*ty), TypeKind::Boolean))
}

#[test]
fn the_self_reference_reads_what_the_bare_name_reads() {
    for expression in [
        "ПриЗаписиПерепроводить",
        "ЭтотОбъект.ПриЗаписиПерепроводить",
        "ЭтаФорма.ПриЗаписиПерепроводить",
        "ThisObject.RepostOnWrite",
        // A property of the form itself, not of the extension.
        "ЭтотОбъект.Модифицированность",
    ] {
        assert!(is_boolean(DOCUMENT_FORM, expression), "{expression}");
    }
}

#[test]
fn an_extension_of_another_kind_of_form_adds_nothing() {
    assert!(!is_boolean(CATALOG_FORM, "ЭтотОбъект.ПриЗаписиПерепроводить"));
    assert!(!is_boolean(REPORT_FORM, "ЭтотОбъект.ПриЗаписиПерепроводить"));
}

#[test]
fn another_forms_value_does_not_take_this_modules_extension() {
    let db = setup(
        DOCUMENT_FORM,
        "    Другая = ПолучитьФорму(\"\");\n    Значение = Другая.ПриЗаписиПерепроводить;",
    );
    let inferred = db.infer(FILE);
    assert!(inferred
        .var_types
        .get("значение")
        .is_none_or(|ty| !matches!(db.lookup_type(*ty), TypeKind::Boolean)));
}

#[test]
fn a_read_only_property_of_the_extension_refuses_a_write() {
    let refused = |target: &str| {
        let db = setup(REPORT_FORM, &format!("    {target} = Неопределено;"));
        db.infer(FILE)
            .diagnostics
            .iter()
            .filter(|(_, diagnostic)| {
                matches!(diagnostic, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })
            })
            .count()
    };
    assert_eq!(refused("РежимОтображенияРезультата"), 1);
    assert_eq!(refused("ЭтотОбъект.РежимОтображенияРезультата"), 1);
    assert_eq!(refused("ЭтотОбъект.ВариантМодифицирован"), 0);
}

fn setup_custom_form(form_xml: &str, module_text: &str) -> (TempDir, RootDatabaseImpl) {
    let temp = stdx::test_temp::tempdir().expect("tempdir");
    let root = temp.path();
    let form_dir = root.join("Reports/Отчет1/Forms/Форма/Ext");
    std::fs::create_dir_all(form_dir.join("Form")).expect("create form dirs");
    std::fs::write(
        root.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="11111111-1111-1111-1111-111111111111">
        <Properties><Name>Конфигурация1</Name></Properties>
        <ChildObjects><Report>Отчет1</Report></ChildObjects>
    </Configuration>
</MetaDataObject>"#,
    )
    .expect("write Configuration.xml");
    std::fs::write(
        root.join("Reports/Отчет1.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Report uuid="22222222-2222-2222-2222-222222222222">
        <Properties><Name>Отчет1</Name></Properties>
        <ChildObjects><Form>Форма</Form></ChildObjects>
    </Report>
</MetaDataObject>"#,
    )
    .expect("write report XML");
    std::fs::write(
        root.join("Reports/Отчет1/Forms/Форма.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Form uuid="33333333-3333-3333-3333-333333333333">
        <Properties>
            <Name>Форма</Name>
            <FormType>Managed</FormType>
        </Properties>
    </Form>
</MetaDataObject>"#,
    )
    .expect("write form descriptor");
    std::fs::write(form_dir.join("Form.xml"), form_xml).expect("write Form.xml");
    let module = form_dir.join("Form/Module.bsl");
    std::fs::write(&module, module_text).expect("write Module.bsl");

    let mut db = RootDatabaseImpl::new();
    let mut files = FileSet::default();
    files.insert(FILE, VfsPath::new(module.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(FILE, SourceRootId(0));
    db.set_file_text(FILE, module_text);
    db.set_all_config_paths(vec![(None, root.to_path_buf())], None);
    (temp, db)
}

#[test]
fn dead_preprocessor_branch_does_not_resolve_extension_properties() {
    let db = setup(
        REPORT_FORM,
        "#Если Сервер И Не Сервер Тогда\n    \
         ЭтотОбъект.РежимОтображенияРезультата = Неопределено;\n\
         #КонецЕсли",
    );
    let readonly = db
        .infer(FILE)
        .diagnostics
        .iter()
        .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
        .count();
    assert_eq!(readonly, 0);

    let db = setup(
        DOCUMENT_FORM,
        "#Если Сервер И Не Сервер Тогда\n    \
         Значение = ЭтотОбъект.ПриЗаписиПерепроводить;\n\
         #КонецЕсли",
    );
    let inferred = db.infer(FILE);
    assert!(inferred
        .var_types
        .get("значение")
        .is_none_or(|ty| !matches!(db.lookup_type(*ty), TypeKind::Boolean)));
}

#[test]
fn opaque_main_attribute_does_not_borrow_foreign_extension_properties() {
    let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.20">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type/>
            <MainAttribute>true</MainAttribute>
        </Attribute>
    </Attributes>
</Form>"#;
    let module = "&НаСервере\nПроцедура Тест()\n    \
                  Значение = ЭтотОбъект.ПриЗаписиПерепроводить;\n    \
                  ЭтотОбъект.РежимОтображенияРезультата = Неопределено;\n\
                  КонецПроцедуры\n";
    let (_temp, db) = setup_custom_form(form_xml, module);
    let inferred = db.infer(FILE);
    assert!(inferred
        .var_types
        .get("значение")
        .is_none_or(|ty| !matches!(db.lookup_type(*ty), TypeKind::Boolean)));
    assert_eq!(
        inferred
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        0
    );
}

#[test]
fn form_attribute_takes_precedence_over_extension_property_on_write() {
    let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.20">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type><v8:Type>cfg:ReportObject.Отчет1</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
        <Attribute name="ВариантМодифицирован" id="2">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
        <Attribute name="РежимОтображенияРезультата" id="3">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#;
    let module = "&НаСервере\nПроцедура Тест()\n    \
                  ЭтотОбъект.ВариантМодифицирован = \"текст\";\n    \
                  ЭтотОбъект.РежимОтображенияРезультата = \"текст\";\n\
                  КонецПроцедуры\n";
    let (_temp, db) = setup_custom_form(form_xml, module);
    let inferred = db.infer(FILE);
    let diagnostics: Vec<_> = inferred
        .diagnostics
        .iter()
        .filter(|(_, d)| {
            matches!(
                d,
                InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }
                    | InferenceDiagnostic::PropertyAssignmentTypeMismatch { .. }
            )
        })
        .collect();
    assert!(diagnostics.is_empty(), "unexpected diagnostics: {diagnostics:?}");
}

#[test]
fn extension_property_checks_member_environment() {
    let root =
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let mut db = RootDatabaseImpl::new();
    let mut files = FileSet::default();
    files.insert(FILE, VfsPath::new(root.join(DOCUMENT_FORM).to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(FILE, SourceRootId(0));
    db.set_file_text(
        FILE,
        "&НаКлиенте\nПроцедура Тест()\n    Значение = ЭтотОбъект.ВыборДоступен;\nКонецПроцедуры\n",
    );
    db.set_all_config_paths(vec![(None, root)], None);
    let mut env = EnvOptions::default();
    env.client_environments = env.client_environments | EnvFlags::MOBILE_CLIENT;
    env.checked_environments = env.checked_environments | EnvFlags::MOBILE_CLIENT;
    db.set_env_options(env);

    let unavailable = db
        .infer(FILE)
        .diagnostics
        .iter()
        .filter(|(_, d)| matches!(d, InferenceDiagnostic::UnavailableInEnvironment { .. }))
        .count();
    assert_eq!(unavailable, 1);
}
