//! `Ссылка.ПолучитьОбъект()` and `Документы.<Имя>.НайтиПоНомеру()` are documented to return
//! the object or the reference, or `Неопределено`. The result keeps the type of the receiver's
//! metadata object, so a misspelled member of it is found.

use hir::{HirDatabase, InferenceDiagnostic};
use ide::{
    find_references_by_name, ReferenceAnchor, ReferenceArea, ReferencesOutcome, ReferencesRequest,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::metadata::{MdoEntry, MetadataListingData};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, FileSet, VfsPath};

/// Names of the unresolved fields and methods of an object module of a configuration with the
/// catalog `Справочник1` (attributes `Реквизит1`..`Реквизит3`) and the document `Документ1`
/// (attribute `Реквизит1`).
fn unresolved_members(text: &str) -> Vec<String> {
    let config =
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let path = config.join("DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl");
    let mut db = RootDatabaseImpl::new();
    let file_id = FileId(0);
    let mut file_set = FileSet::default();
    file_set.insert(file_id, VfsPath::new(path.to_string_lossy().as_ref()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(file_id, SourceRootId(0));
    db.set_file_text(file_id, text);
    db.set_all_config_paths(vec![(None, config)], None);
    let mut found: Vec<String> = db
        .infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, diagnostic)| match diagnostic {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                Some(field_name.as_str().to_string())
            }
            InferenceDiagnostic::UnresolvedMethodCall { method_name, .. } => {
                Some(method_name.as_str().to_string())
            }
            _ => None,
        })
        .collect();
    found.sort();
    found
}

#[test]
fn misspelled_members_of_an_object_got_from_a_reference_are_found() {
    let found = unresolved_members(
        r#"Процедура Тест() Экспорт
	Объект = Справочники.Справочник1.ПустаяСсылка().ПолучитьОбъект();
	Объект.Реквизит1 = "";
	Объект.Реквизит1Опечатка = "";
	Если Объект <> Неопределено Тогда
		Объект.Записать();
		Объект.ЗаписатьОпечатка();
	КонецЕсли;
КонецПроцедуры
"#,
    );
    assert_eq!(found, ["ЗаписатьОпечатка", "Реквизит1Опечатка"]);
}

#[test]
fn misspelled_field_of_a_document_found_by_number_is_found() {
    let found = unresolved_members(
        r#"Процедура Тест() Экспорт
	Документ = Документы.Документ1.НайтиПоНомеру("1");
	Х = Документ.Реквизит1;
	Х = Документ.Реквизит1Опечатка;
КонецПроцедуры
"#,
    );
    assert_eq!(found, ["Реквизит1Опечатка"]);
}

#[test]
fn method_call_through_copy_in_sibling_branch_follows_reaching_write() {
    let found = unresolved_members(
        r#"Процедура Тест(Флаг) Экспорт
	Приемник = Документы.Документ1.СоздатьДокумент();
	Если Флаг Тогда
		Приемник = Документы.Документ1.НайтиПоНомеру("1");
	Иначе
		Копия = Приемник;
		Копия.Записать();
	КонецЕсли;
КонецПроцедуры
"#,
    );
    assert!(found.is_empty(), "stale sibling-branch write must not reach copy: {found:?}");
}

#[test]
fn copy_of_chain_with_stale_intermediate_receiver_does_not_report_false_miss() {
    let found = unresolved_members(
        r#"Процедура Тест(Флаг) Экспорт
	Источник = Документы.Документ1.НайтиПоНомеру("1");
	Если Флаг Тогда
		Источник = Справочники.Справочник1.ПустаяСсылка();
	Иначе
		Копия = Источник.ПолучитьОбъект();
		Копия.УстановитьНовыйНомер();
	КонецЕсли;
КонецПроцедуры
"#,
    );
    assert!(
        found.is_empty(),
        "stale intermediate receiver in copied chain must not fire: {found:?}"
    );
}

#[test]
fn method_call_in_branch_condition_uses_header_reaching_defs() {
    let found = unresolved_members(
        r#"Процедура Тест(Флаг) Экспорт
	Док = Документы.Документ1.СоздатьДокумент();
	Если Док.Ссылка.ПустаяОпечатка() Тогда Возврат; КонецЕсли;
	Если Флаг Тогда
		Док = Документы.Документ1.НайтиПоНомеру("1");
	Иначе
		Копия = Док;
		Если Копия.ЭтоНовый() Тогда Возврат; КонецЕсли;
	КонецЕсли;
КонецПроцедуры
"#,
    );
    assert_eq!(found, ["ПустаяОпечатка"]);
}

#[test]
fn chain_off_local_with_ternary_rhs_still_reports_unresolved_method() {
    let found = unresolved_members(
        r#"Процедура Тест(Флаг) Экспорт
	Объект = ?(Флаг, Документы.Документ1.НайтиПоНомеру("1"), Документы.Документ1.НайтиПоНомеру("1"));
	Объект.ПолучитьОбъект().НесуществующийМетод();
КонецПроцедуры
"#,
    );
    assert_eq!(found, ["НесуществующийМетод"]);
}

#[test]
fn stale_receiver_in_ternary_and_while_loop_back_edge_does_not_report_false_miss() {
    let found = unresolved_members(
        r#"Процедура Тест(Флаг, Выбор, Граница) Экспорт
	Источник = ?(Выбор, Документы.Документ1.НайтиПоНомеру("1"), Документы.Документ1.НайтиПоНомеру("2"));
	Если Флаг Тогда
		Источник = Справочники.Справочник1.ПустаяСсылка();
	Иначе
		Источник.ПолучитьОбъект().УстановитьНовыйНомер();
	КонецЕсли;
	Текущий = Документы.Документ1.НайтиПоНомеру("1");
	Если Флаг Тогда
		Текущий = Справочники.Справочник1.ПустаяСсылка();
	Иначе
		Пока Текущий.ПолучитьОбъект().МоментВремени() < Граница Цикл
			Текущий = Документы.Документ1.НайтиПоНомеру("2");
		КонецЦикла;
	КонецЕсли;
КонецПроцедуры
"#,
    );
    assert!(found.is_empty(), "stale sibling-branch type must not fire: {found:?}");
}

#[test]
fn inference_and_navigation_agree_on_user_method_through_nullable_object() {
    let config =
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"));
    let catalog_xml = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bsl-metadata/fixtures/designer/Catalogs/Справочник1.xml"
    ));
    let files = [
        (
            "Catalogs/Справочник1/Ext/ObjectModule.bsl",
            "Процедура Записать(Реквизит1, Реквизит2) Экспорт\nКонецПроцедуры\n",
        ),
        ("Catalogs/Справочник1.xml", catalog_xml),
        (
            "CommonModules/Вызывающий/Ext/Module.bsl",
            "Процедура Прогон() Экспорт\n\tОбъект = Справочники.Справочник1.ПустаяСсылка().ПолучитьОбъект();\n\tОбъект.Записать();\nКонецПроцедуры\n",
        ),
    ];

    let mut db = RootDatabaseImpl::new();
    let ids: Vec<FileId> = (0..files.len()).map(|i| FileId(i as u32)).collect();
    let mut file_set = FileSet::default();
    for (id, (rel, _)) in ids.iter().zip(&files) {
        file_set.insert(*id, VfsPath::from(config.join(rel)));
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for (id, (_, text)) in ids.iter().zip(&files) {
        db.set_file_source_root(*id, SourceRootId(0));
        db.set_file_text(*id, text);
    }
    db.set_all_config_paths(vec![(None, config.clone())], None);
    db.set_metadata_listing(
        &config.to_string_lossy(),
        MetadataListingData {
            entries: vec![MdoEntry {
                kind: bsl_metadata::MdoType::Catalog,
                name: "Справочник1".to_string(),
                main: ids[1],
                predefined: None,
            }],
            ..MetadataListingData::default()
        },
    );

    let (object_module, caller_file) = (ids[0], ids[2]);
    let arity: Vec<(usize, usize, usize)> = db
        .arg_diagnostics(caller_file)
        .iter()
        .filter_map(|(_, diagnostic)| match diagnostic {
            InferenceDiagnostic::MismatchedArgCount {
                required_count, total_count, found, ..
            } => Some((*required_count, *total_count, *found)),
            _ => None,
        })
        .collect();
    assert_eq!(arity, vec![(2, 2, 0)]);

    let result = find_references_by_name(
        &db,
        &ReferencesRequest {
            anchor: ReferenceAnchor::Name("Справочник.Справочник1.Записать".to_string()),
            anchor_files: None,
            area: ReferenceArea::default(),
            kinds: None,
            include_declaration: true,
            max_files: 2000,
        },
        &[],
    );
    assert_eq!(result.outcome, ReferencesOutcome::Resolved, "{:?}", result.outcome);
    let hit_files: Vec<FileId> = result.hits.iter().map(|hit| hit.file_id).collect();
    assert!(hit_files.contains(&object_module), "declaration hit missing: {hit_files:?}");
    assert!(
        hit_files.contains(&caller_file),
        "call through nullable object must resolve to user method: {hit_files:?}"
    );
}
