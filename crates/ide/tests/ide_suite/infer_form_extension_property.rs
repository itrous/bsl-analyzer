//! A property the main attribute's extension adds to a managed form (`ПриЗаписиПерепроводить`
//! of a document form) belongs to `ЭтотОбъект` exactly as it belongs to the bare name.

use hir::{HirDatabase, InferenceDiagnostic, TypeKernelDb, TypeKind};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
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
