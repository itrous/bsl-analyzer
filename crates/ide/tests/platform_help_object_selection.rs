//! `Справочники.<Имя>.Выбрать()` keeps the object it selects: the selection answers its own
//! methods and the members of the object, on the built-in interface facts.

use bsl_platform::{install_platform_help, PlatformHelp, PlatformHelpRequest};
use hir::{
    HirDatabase, ImplicitDatabaseReadKind, InferenceDiagnostic, MetadataKind, TypeId, TypeKernelDb,
    TypeKind,
};
use ide::Analysis;
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

fn setup(text: &str) -> (RootDatabaseImpl, FileId) {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).expect("bundled facts");
    let _ = install_platform_help(help);
    let config =
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut files = FileSet::default();
    files.insert(file_id, VfsPath::new("/test.bsl"));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(files));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, text);
    db.set_all_config_paths(vec![(None, config)], None);
    (db, file_id)
}

/// The labels offered at `$0`.
fn labels(text: &str) -> Vec<String> {
    let offset = text.find("$0").expect("cursor marker") as u32;
    let (db, file_id) = setup(&text.replacen("$0", "", 1));
    Analysis::from_database(db)
        .completions(file_id, offset, None, ide::Locale::Ru)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

fn assert_offers(text: &str, expected: &[&str]) {
    let offered = labels(text);
    for label in expected {
        assert!(offered.iter().any(|l| l == label), "`{label}` in {text}\noffered: {offered:?}");
    }
}

fn local_ty(db: &RootDatabaseImpl, file_id: FileId, name_lower: &str) -> TypeId {
    db.infer(file_id)
        .implicit_locals_by_body
        .values()
        .find_map(|locals| locals.get(name_lower))
        .and_then(|info| info.assignments.last())
        .map(|assignment| assignment.ty)
        .unwrap_or_else(|| panic!("`{name_lower}` must be an inferred local"))
}

fn is_metadata(db: &RootDatabaseImpl, ty: TypeId, kind: MetadataKind, name: &str) -> bool {
    matches!(db.lookup_type(ty), TypeKind::MetadataRef(f) if f.kind == kind && f.name.as_str() == name)
}

const CATALOG_MEMBERS: &[&str] =
    &["Следующий", "ПолучитьОбъект", "Код", "Реквизит1", "ТабличнаяЧасть1"];

#[test]
fn a_catalog_selection_offers_its_methods_and_the_catalog_attributes() {
    assert_offers("Выборка = Справочники.Справочник1.Выбрать();\nВыборка.$0\n", CATALOG_MEMBERS);
}

#[test]
fn a_catalog_selection_is_completed_inside_and_after_its_loop() {
    assert_offers(
        "Выборка = Справочники.Справочник1.Выбрать();\nПока Выборка.Следующий() Цикл\n\tВыборка.$0\nКонецЦикла;\n",
        CATALOG_MEMBERS,
    );
    assert_offers(
        "Выборка = Справочники.Справочник1.Выбрать();\nПока Выборка.Следующий() Цикл\nКонецЦикла;\nВыборка.$0\n",
        CATALOG_MEMBERS,
    );
}

#[test]
fn a_selection_is_completed_in_a_procedure() {
    assert_offers(
        "Процедура Тест()\n\tВыборка = Справочники.Справочник1.ВыбратьИерархически();\n\tВыборка.$0\nКонецПроцедуры\n",
        CATALOG_MEMBERS,
    );
    assert_offers(
        "Процедура Тест()\n\tВыборка = Документы.Документ1.Выбрать();\n\tВыборка.$0\nКонецПроцедуры\n",
        &["Следующий", "Реквизит1", "Товары"],
    );
}

#[test]
fn hover_names_the_selected_catalog() {
    let text = "Процедура Тест()\n\tВыборка = Справочники.Справочник1.Выбрать();\n\tА = Выборка;\nКонецПроцедуры\n";
    let offset = text.rfind("Выборка").expect("the read of the selection") as u32 + 2;
    let (db, file_id) = setup(text);
    let markup = Analysis::from_database(db)
        .hover(file_id, offset, ide::Locale::Ru)
        .expect("hover over a typed local")
        .markup;
    assert!(markup.contains("СправочникВыборка.Справочник1"), "{markup}");
}

#[test]
fn a_selection_gives_the_object_and_the_reference_it_stands_on() {
    let (db, file_id) = setup(
        "Процедура Тест()\n\tВыборка = Справочники.Справочник1.Выбрать();\n\tОбъект = Выборка.ПолучитьОбъект();\n\tСсылка = Выборка.Ссылка;\nКонецПроцедуры\n",
    );
    let selection = MetadataKind::Selection { parent: bsl_metadata::MdoType::Catalog };
    assert!(is_metadata(&db, local_ty(&db, file_id, "выборка"), selection, "Справочник1"));
    let reference = local_ty(&db, file_id, "ссылка");
    assert!(is_metadata(&db, reference, MetadataKind::CatalogRef, "Справочник1"));
    let object = local_ty(&db, file_id, "объект");
    let TypeKind::Union(arms) = db.lookup_type(object) else {
        panic!("an object or Неопределено, got {:?}", db.lookup_type(object));
    };
    assert!(
        arms.iter().any(|arm| is_metadata(&db, *arm, MetadataKind::CatalogObject, "Справочник1")),
        "{arms:?}"
    );
}

#[test]
fn a_selection_is_read_only_and_has_no_foreign_fields() {
    let (db, file_id) = setup(
        "// Параметры:\n//  Выборка - СправочникВыборка - выборка\nПроцедура Разобрать(Выборка)\nКонецПроцедуры\n\nПроцедура Тест()\n\tВыборка = Справочники.Справочник1.Выбрать();\n\tА = Выборка.Реквизит1;\n\tБ = Выборка.НетТакогоРеквизита;\n\tВыборка.Реквизит2 = А;\n\tВыборка.Код = А;\n\tВыборка.НетТакогоМетода();\n\tРазобрать(Выборка);\nКонецПроцедуры\n",
    );
    let inferred = db.infer(file_id);
    let mut unresolved = Vec::new();
    let mut read_only = Vec::new();
    for (_, diagnostic) in inferred.diagnostics.iter() {
        match diagnostic {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                unresolved.push(field_name.as_str().to_owned())
            }
            InferenceDiagnostic::ReadOnlyPropertyAssignment { field_name, .. } => {
                read_only.push(field_name.as_str().to_owned())
            }
            InferenceDiagnostic::TypeMismatch { .. }
            | InferenceDiagnostic::UnresolvedMethodCall { .. } => panic!("{diagnostic:?}"),
            _ => {}
        }
    }
    assert_eq!(unresolved, ["НетТакогоРеквизита"]);
    read_only.sort();
    assert_eq!(read_only, ["Код", "Реквизит2"]);
}

#[test]
fn only_a_read_through_the_reference_of_a_selection_is_an_implicit_one() {
    let (db, file_id) = setup(
        "Процедура Тест()\n\tВыборка = Справочники.Справочник1.Выбрать();\n\tПока Выборка.Следующий() Цикл\n\t\tА = Выборка.Реквизит1;\n\t\tБ = Выборка.Ссылка.Реквизит2;\n\tКонецЦикла;\nКонецПроцедуры\n",
    );
    let inferred = db.infer(file_id);
    let reads: Vec<&str> = inferred
        .diagnostics
        .iter()
        .filter_map(|(_, diagnostic)| match diagnostic {
            InferenceDiagnostic::ImplicitDatabaseRead {
                kind: ImplicitDatabaseReadKind::RefAttribute { field },
                ..
            } => Some(field.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reads, ["Реквизит2"]);
}
