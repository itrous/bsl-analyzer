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
        "// Параметры:\n//  Выборка - СправочникВыборка - выборка\nПроцедура Разобрать(Выборка)\nКонецПроцедуры\n\n// Параметры:\n//  Флаг - Булево - флаг\nПроцедура Несовместимо(Флаг)\nКонецПроцедуры\n\n// Параметры:\n//  Выборка - ДокументВыборка - выборка\nПроцедура ЧужаяВыборка(Выборка)\nКонецПроцедуры\n\nПроцедура Тест()\n\tВыборка = Справочники.Справочник1.Выбрать();\n\tА = Выборка.Реквизит1;\n\tБ = Выборка.НетТакогоРеквизита;\n\tВ = Выборка.ИмяТабличнойЧасти;\n\tВыборка.Реквизит2 = А;\n\tВыборка.Код = А;\n\tВыборка.НетТакогоМетода();\n\tРазобрать(Выборка);\n\tНесовместимо(Выборка);\n\tЧужаяВыборка(Выборка);\nКонецПроцедуры\n",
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
            InferenceDiagnostic::UnresolvedMethodCall { .. } => panic!("{diagnostic:?}"),
            _ => {}
        }
    }
    unresolved.sort();
    assert_eq!(unresolved, ["ИмяТабличнойЧасти", "НетТакогоРеквизита"]);
    read_only.sort();
    assert_eq!(read_only, ["Код", "Реквизит2"]);

    let arg_diags = db.arg_diagnostics(file_id);
    let mismatches: Vec<TypeKind> = arg_diags
        .iter()
        .filter_map(|(_, d)| match d {
            InferenceDiagnostic::TypeMismatch { expected, .. } => {
                Some(db.lookup_type(*expected).clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        mismatches.len(),
        2,
        "compatible СправочникВыборка must pass while Булево and ДокументВыборка mismatch: {mismatches:?}"
    );
    assert!(mismatches.iter().any(|k| matches!(k, TypeKind::Boolean)), "{mismatches:?}");
    assert!(
        mismatches.iter().any(
            |k| matches!(k, TypeKind::PlatformObject(f) if f.name.as_str() == "ДокументВыборка")
        ),
        "{mismatches:?}"
    );
}

#[test]
fn selection_completion_omits_documentation_placeholders() {
    let offered = labels("Выборка = Справочники.Справочник1.Выбрать();\nВыборка.$0\n");
    for placeholder in ["ИмяРеквизита", "ИмяОбщегоРеквизита", "ИмяТабличнойЧасти"]
    {
        assert!(
            !offered.iter().any(|l| l == placeholder),
            "placeholder `{placeholder}` must not appear in completion: {offered:?}"
        );
    }
}

#[test]
fn unreachable_selection_write_does_not_mark_writable_object_readonly() {
    let (db, file_id) = setup(
        "Процедура Тест(Флаг)\n\
         \tДанные = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tЕсли Флаг Тогда\n\
         \t\tДанные = Справочники.Справочник1.Выбрать();\n\
         \t\tВозврат;\n\
         \tКонецЕсли;\n\
         \tДанные.Реквизит1 = \"А\";\n\
         КонецПроцедуры\n",
    );
    let inferred = db.infer(file_id);
    assert!(
        inferred
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })),
        "dead early-return selection write must not cause ReadOnlyPropertyAssignment: {:?}",
        inferred.diagnostics
    );

    let (db_branch, file_branch) = setup(
        "Процедура Тест(Флаг)\n\
         \tЕсли Флаг Тогда\n\
         \t\tДанные = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tИначе\n\
         \t\tДанные = Справочники.Справочник1.Выбрать();\n\
         \tКонецЕсли;\n\
         \tДанные.Реквизит1 = \"А\";\n\
         КонецПроцедуры\n",
    );
    let inferred_branch = db_branch.infer(file_branch);
    assert!(
        inferred_branch
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })),
        "sibling writable branch must not trigger ReadOnlyPropertyAssignment: {:?}",
        inferred_branch.diagnostics
    );

    let (db_union, file_union) = setup(
        "Функция НайтиВыборку(Флаг)\n\
         \tЕсли Флаг Тогда\n\
         \t\tВозврат Справочники.Справочник1.Выбрать();\n\
         \tКонецЕсли;\n\
         \tВозврат Неопределено;\n\
         КонецФункции\n\
         Процедура Тест(Флаг, Условие)\n\
         \tДанные = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tЕсли Флаг Тогда\n\
         \t\tДанные = НайтиВыборку(Условие);\n\
         \t\tВозврат;\n\
         \tКонецЕсли;\n\
         \tДанные.Реквизит1 = 1;\n\
         КонецПроцедуры\n",
    );
    assert!(
        db_union
            .infer(file_union)
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })),
        "dead early-return union selection write must not cause ReadOnlyPropertyAssignment"
    );

    let (db_byref, file_byref) = setup(
        "Процедура СоздатьВместоВыборки(Значение)\n\
         \tЗначение = Справочники.Справочник1.СоздатьЭлемент();\n\
         КонецПроцедуры\n\
         Процедура Тест()\n\
         \tДанные = Справочники.Справочник1.Выбрать();\n\
         \tСоздатьВместоВыборки(Данные);\n\
         \tДанные.Реквизит1 = 1;\n\
         КонецПроцедуры\n",
    );
    assert!(
        db_byref
            .infer(file_byref)
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })),
        "by-ref call replacing selection must not cause ReadOnlyPropertyAssignment"
    );

    let (db_alias, file_alias) = setup(
        "Процедура ВыдатьЭлемент(Х)\n\
         \tХ = Справочники.Справочник1.СоздатьЭлемент();\n\
         КонецПроцедуры\n\
         Процедура Проверить(А, Б, Знач Флаг)\n\
         \tА = ?(Флаг, Справочники.Справочник1.Выбрать(), Справочники.Справочник1.ВыбратьИерархически());\n\
         \tВыдатьЭлемент(Б);\n\
         \tА.Реквизит1 = \"текст\";\n\
         КонецПроцедуры\n\
         Процедура Тест()\n\
         \tДанные = Неопределено;\n\
         \tПроверить(Данные, Данные, Истина);\n\
         КонецПроцедуры\n",
    );
    assert!(
        db_alias
            .infer(file_alias)
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. })),
        "by-ref parameter aliasing must not cause ReadOnlyPropertyAssignment"
    );
}

#[test]
fn ternary_over_readonly_receivers_keeps_readonly_assignment_diagnostic() {
    let (db_obj, file_obj) = setup(
        "Процедура Тест(Флаг)\n\
         \tПервый = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tВторой = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tДанные = ?(Флаг, Первый, Второй);\n\
         \tДанные.Ссылка = Первый.Ссылка;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_obj
            .infer(file_obj)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_sel, file_sel) = setup(
        "Процедура Тест(Флаг)\n\
         \tДанные = ?(Флаг, Справочники.Справочник1.Выбрать(), Справочники.Справочник1.Выбрать());\n\
         \tДанные.Реквизит2 = 1;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_sel
            .infer(file_sel)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_undef_sel, file_undef_sel) = setup(
        "Функция НайтиВыборку(Флаг)\n\
         \tЕсли Флаг Тогда\n\
         \t\tВозврат Справочники.Справочник1.Выбрать();\n\
         \tКонецЕсли;\n\
         \tВозврат Неопределено;\n\
         КонецФункции\n\
         Процедура Тест(Флаг)\n\
         \tДанные = НайтиВыборку(Флаг);\n\
         \tДанные.Реквизит2 = 1;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_undef_sel
            .infer(file_undef_sel)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_sel_obj, file_sel_obj) = setup(
        "Процедура Тест()\n\
         \tВыборка = Справочники.Справочник1.Выбрать();\n\
         \tОбъект = Выборка.ПолучитьОбъект();\n\
         \tОбъект.Ссылка = Выборка.Ссылка;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_sel_obj
            .infer(file_sel_obj)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_get_obj, file_get_obj) = setup(
        "Процедура Тест()\n\
         \tСс = Справочники.Справочник1.НайтиПоКоду(\"001\");\n\
         \tЭл = Сс.ПолучитьОбъект();\n\
         \tЕсли Эл <> Неопределено Тогда\n\
         \t\tЭл.Ссылка = Сс;\n\
         \tКонецЕсли;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_get_obj
            .infer(file_get_obj)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_out_param, file_out_param) = setup(
        "Процедура Тест(Элемент)\n\
         \tЭлемент = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tЭлемент.Ссылка = Неопределено;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_out_param
            .infer(file_out_param)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_sel_param, file_sel_param) = setup(
        "Процедура Тест(Выборка)\n\
         \tВыборка = Справочники.Справочник1.Выбрать();\n\
         \tВыборка.Реквизит2 = 1;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_sel_param
            .infer(file_sel_param)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );

    let (db_two_param_no_alias, file_two_param_no_alias) = setup(
        "Процедура Тест(Элемент, Ссылка)\n\
         \tЭлемент = Справочники.Справочник1.СоздатьЭлемент();\n\
         \tЭлемент.Ссылка = Ссылка;\n\
         КонецПроцедуры\n",
    );
    assert_eq!(
        db_two_param_no_alias
            .infer(file_two_param_no_alias)
            .diagnostics
            .iter()
            .filter(|(_, d)| matches!(d, InferenceDiagnostic::ReadOnlyPropertyAssignment { .. }))
            .count(),
        1
    );
}

#[test]
fn generic_selection_ru_and_en_doc_types_are_compatible() {
    let (db, file_id) = setup(
        "// Возвращаемое значение:\n\
         //  СправочникВыборка - выборка\n\
         Функция ПрочитатьСправочник()\n\
         \tВозврат Справочники.Справочник1.Выбрать();\n\
         КонецФункции\n\n\
         // Параметры:\n\
         //  Данные - CatalogSelection - выборка\n\
         Процедура Обработать(Данные)\n\
         КонецПроцедуры\n\n\
         Процедура Тест()\n\
         \tОбработать(ПрочитатьСправочник());\n\
         КонецПроцедуры\n",
    );
    assert!(
        db.arg_diagnostics(file_id)
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::TypeMismatch { .. })),
        "СправочникВыборка and CatalogSelection must be compatible: {:?}",
        db.arg_diagnostics(file_id)
    );
}

#[test]
fn selection_identity_is_case_insensitive_on_object_name() {
    let (db, file_id) = setup(
        "Процедура Тест()\n\
         \tА = Справочники.Справочник1.Выбрать();\n\
         \tБ = Справочники.справочник1.Выбрать();\n\
         \tОбА = А.ПолучитьОбъект();\n\
         \tОбБ = Б.ПолучитьОбъект();\n\
         КонецПроцедуры\n",
    );
    assert!(hir::type_assignable(&db, local_ty(&db, file_id, "а"), local_ty(&db, file_id, "б")));
    assert!(hir::type_assignable(
        &db,
        local_ty(&db, file_id, "оба"),
        local_ty(&db, file_id, "обб")
    ));
}

#[test]
fn calculation_chart_selection_recognizes_alternate_english_standard_field_name() {
    let (db, file_id) = setup(
        "Процедура Тест()\n\
         \tВ = ПланыВидовРасчета.ПланВидовРасчета1.Выбрать();\n\
         \tА = В.ActionPeriodIsBasic;\n\
         \tБ = В.EffectivePeriodIsBase;\n\
         КонецПроцедуры\n",
    );
    let inferred = db.infer(file_id);
    assert!(
        inferred
            .diagnostics
            .iter()
            .all(|(_, d)| !matches!(d, InferenceDiagnostic::UnresolvedField { .. })),
        "unexpected UnresolvedField: {:?}",
        inferred.diagnostics
    );
    assert_eq!(local_ty(&db, file_id, "а"), local_ty(&db, file_id, "б"));
    assert!(matches!(db.lookup_type(local_ty(&db, file_id, "б")), TypeKind::Boolean));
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
