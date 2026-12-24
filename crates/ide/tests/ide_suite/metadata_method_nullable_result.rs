//! `Ссылка.ПолучитьОбъект()` and `Документы.<Имя>.НайтиПоНомеру()` are documented to return
//! the object or the reference, or `Неопределено`. The result keeps the type of the receiver's
//! metadata object, so a misspelled member of it is found.

use hir::{HirDatabase, InferenceDiagnostic};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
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
