//! A function that returns a catalog reference on one path and a value of unknown type on another
//! is typed as the reference only, but the value it hands out may be anything. A field or a method
//! read through such a call is not a defect of the checked code: the receiver is closed only while
//! every value the call can produce is known.

use hir::{HirDatabase, InferenceDiagnostic, TypeKernelDb, TypeKind};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use vfs::{FileId, VfsPath};

const OBJECT_MODULE: &str = "DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl";
const COMMON_MODULE: &str = "CommonModules/ПервыйОбщийМодуль/Ext/Module.bsl";

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

/// The object module of a data processor of a configuration whose catalog `Справочник1` has the
/// attributes `Реквизит1`..`Реквизит3`, and, when given, the text of the common module
/// `ПервыйОбщийМодуль` next to it.
fn setup(text: &str, common: Option<&str>) -> (RootDatabaseImpl, FileId) {
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    let object_file = FileId::from_raw(1);
    let object_path = designer_fixture_path().join(OBJECT_MODULE);
    file_set.insert(object_file, VfsPath::new(object_path.to_string_lossy().to_string()));
    if let Some(common_text) = common {
        let common_file = FileId::from_raw(2);
        let common_path = designer_fixture_path().join(COMMON_MODULE);
        file_set.insert(common_file, VfsPath::new(common_path.to_string_lossy().to_string()));
        db.set_file_text(common_file, common_text);
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(object_file, SourceRootId(0));
    if common.is_some() {
        db.set_file_source_root(FileId::from_raw(2), SourceRootId(0));
    }
    db.set_file_text(object_file, text);
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    (db, object_file)
}

/// The names of the fields and methods the analyzer reports as missing, fields first.
fn misses_with(text: &str, common: Option<&str>) -> (Vec<String>, Vec<String>) {
    let (db, file_id) = setup(text, common);
    let result = db.infer(file_id);
    let mut fields = Vec::new();
    let mut methods = Vec::new();
    for (_, diag) in &result.diagnostics {
        match diag {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                fields.push(field_name.as_str().to_string());
            }
            InferenceDiagnostic::UnresolvedMethodCall { method_name, .. } => {
                methods.push(method_name.as_str().to_string());
            }
            _ => {}
        }
    }
    (fields, methods)
}

fn misses(text: &str) -> (Vec<String>, Vec<String>) {
    misses_with(text, None)
}

fn assert_silent(text: &str) {
    let (fields, methods) = misses(text);
    assert!(fields.is_empty(), "a field read through an open result is reported: {fields:?}");
    assert!(methods.is_empty(), "a method called through an open result is reported: {methods:?}");
}

fn assert_reported(text: &str, fields: &[&str], methods: &[&str]) {
    let (found_fields, found_methods) = misses(text);
    assert_eq!(found_fields, fields, "fields reported");
    assert_eq!(found_methods, methods, "methods reported");
}

#[test]
fn field_and_method_through_a_local_are_silent() {
    assert_silent(
        r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Владелец = ВладелецФормы(Ложь, Сбор);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn field_and_method_directly_on_the_call_are_silent() {
    assert_silent(
        r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Вес = ВладелецФормы(Ложь, Сбор).НетТакогоРеквизита;
	ВладелецФормы(Ложь, Сбор).НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn copy_of_the_local_into_another_local_is_silent() {
    assert_silent(
        r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Владелец = ВладелецФормы(Ложь, Сбор);
	Копия = Владелец;
	Вес = Копия.НетТакогоРеквизита;
	Копия.НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn result_passed_through_a_second_function_is_silent() {
    assert_silent(
        r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Функция Обёртка(ПоТеплице, Объект) Экспорт
	Возврат ВладелецФормы(ПоТеплице, Объект);
КонецФункции

Функция ЧерезЛокальную(ПоТеплице, Объект) Экспорт
	Результат = ВладелецФормы(ПоТеплице, Объект);
	Возврат Результат;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Первый = Обёртка(Ложь, Сбор);
	Вес = Первый.НетТакогоРеквизита;
	Первый.НетТакогоМетода();
	Второй = ЧерезЛокальную(Ложь, Сбор);
	Вес = Второй.НетТакогоРеквизита;
	Второй.НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn call_of_a_common_module_function_is_silent() {
    let common = r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции
"#;
    let text = r#"Процедура Печать(Сбор) Экспорт
	Владелец = ПервыйОбщийМодуль.ВладелецФормы(Ложь, Сбор);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
	Вес = ПервыйОбщийМодуль.ВладелецФормы(Ложь, Сбор).НетТакогоРеквизита;
КонецПроцедуры
"#;
    let (fields, methods) = misses_with(text, Some(common));
    assert!(fields.is_empty(), "a field read through an open common module result: {fields:?}");
    assert!(methods.is_empty(), "a method called through it: {methods:?}");
}

#[test]
fn common_module_function_with_known_results_still_reports() {
    let common = r#"Функция Пустой(ПоТеплице) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции
"#;
    let text = r#"Процедура Печать() Экспорт
	Владелец = ПервыйОбщийМодуль.Пустой(Ложь);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#;
    let (fields, methods) = misses_with(text, Some(common));
    assert_eq!(fields, vec!["НетТакогоРеквизита".to_string()]);
    assert_eq!(methods, vec!["НетТакогоМетода".to_string()]);
}

#[test]
fn the_call_is_still_typed_as_the_reference() {
    let (db, file_id) = setup(
        r#"Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Владелец = ВладелецФормы(Ложь, Сбор);
КонецПроцедуры
"#,
        None,
    );
    let ty = *db.infer(file_id).var_types.get("владелец").expect("the local is typed");
    assert!(
        matches!(db.lookup_type(ty), TypeKind::MetadataRef(facet) if facet.name == "Справочник1"),
        "the open result keeps its type: {:?}",
        db.lookup_type(ty)
    );
}

#[test]
fn one_returned_reference_still_closes_the_result() {
    assert_reported(
        r#"Функция Пустой() Экспорт
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Печать() Экспорт
	Владелец = Пустой();
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
	Вес = Пустой().НетТакогоРеквизита;
КонецПроцедуры
"#,
        &["НетТакогоРеквизита", "НетТакогоРеквизита"],
        &["НетТакогоМетода"],
    );
}

#[test]
fn two_returns_of_the_same_catalog_still_close_the_result() {
    assert_reported(
        r#"Функция Пустой(ПоТеплице) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Печать() Экспорт
	Владелец = Пустой(Ложь);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
        &["НетТакогоРеквизита"],
        &["НетТакогоМетода"],
    );
}

#[test]
fn local_holding_known_values_on_every_path_still_closes_the_result() {
    assert_reported(
        r#"Функция Выбрать(ПоТеплице) Экспорт
	Результат = Справочники.Справочник1.ПустаяСсылка();
	Если ПоТеплице Тогда
		Результат = Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Результат;
КонецФункции

Процедура Печать() Экспорт
	Владелец = Выбрать(Ложь);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
        &["НетТакогоРеквизита"],
        &["НетТакогоМетода"],
    );
}

#[test]
fn recursion_with_known_returns_is_not_open() {
    assert_reported(
        r#"Функция Глубже(Глубина) Экспорт
	Если Глубина = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Глубже(Глубина - 1);
КонецФункции

Функция Чётная(Число) Экспорт
	Если Число = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Нечётная(Число - 1);
КонецФункции

Функция Нечётная(Число) Экспорт
	Если Число = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Чётная(Число - 1);
КонецФункции

Процедура Печать() Экспорт
	Владелец = Глубже(3);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
	Другой = Чётная(4);
	Вес = Другой.НетТакогоРеквизита;
	Другой.НетТакогоМетода();
КонецПроцедуры
"#,
        &["НетТакогоРеквизита", "НетТакогоРеквизита"],
        &["НетТакогоМетода", "НетТакогоМетода"],
    );
}

#[test]
fn recursion_with_an_unknown_return_is_open() {
    assert_silent(
        r#"Функция Глубже(Глубина, Объект) Экспорт
	Если Глубина = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Если Глубина = 1 Тогда
		Возврат Объект;
	КонецЕсли;
	Возврат Глубже(Глубина - 1, Объект);
КонецФункции

Процедура Печать(Сбор) Экспорт
	Владелец = Глубже(3, Сбор);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn undefined_as_the_second_arm_is_not_an_open_result() {
    let with_undefined = misses(
        r#"Функция Найти(ПоТеплице) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Неопределено;
КонецФункции

Процедура Печать() Экспорт
	Владелец = Найти(Ложь);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
    );
    let bare_return = misses(
        r#"Функция Найти(ПоТеплице) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат;
КонецФункции

Процедура Печать() Экспорт
	Владелец = Найти(Ложь);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
    );
    assert_eq!(
        with_undefined,
        (vec!["НетТакогоРеквизита".to_string()], vec!["НетТакогоМетода".to_string()]),
        "a reference or Undefined is closed on the reference itself, not an open result"
    );
    assert_eq!(
        bare_return,
        (vec!["НетТакогоРеквизита".to_string()], vec!["НетТакогоМетода".to_string()]),
        "a bare return adds no arm to the result type, so the reference still closes it"
    );
}

#[test]
fn reference_undefined_and_unknown_arm_keeps_the_result_open() {
    assert_silent(
        r#"Функция Найти(Режим, Ссылка) Экспорт
	Если Режим = 1 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	ИначеЕсли Режим = 2 Тогда
		Возврат Неопределено;
	КонецЕсли;
	Возврат Ссылка;
КонецФункции

Процедура Печать(Док) Экспорт
	Владелец = Найти(3, Док);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
    );
}

#[test]
fn documented_return_keeps_deciding_over_an_unknown_arm() {
    assert_reported(
        r#"// Возвращаемое значение:
//  СправочникСсылка.Справочник1 - владелец.
Функция ВладелецФормы(ПоТеплице, Объект) Экспорт
	Если ПоТеплице Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат Объект;
КонецФункции

Процедура Печать(Сбор) Экспорт
	Владелец = ВладелецФормы(Ложь, Сбор);
	Вес = Владелец.НетТакогоРеквизита;
	Владелец.НетТакогоМетода();
КонецПроцедуры
"#,
        &["НетТакогоРеквизита"],
        &["НетТакогоМетода"],
    );
}

/// The woven module of an extension that changes `Получить` of the common module `ПервыйОбщийМодуль`:
/// the names of the fields and methods reported as missing, fields first.
fn effective_misses(base: &str, extension: &str) -> (Vec<String>, Vec<String>) {
    let extension_dir = stdx::test_temp::tempdir().unwrap();
    let extension_root = extension_dir.path().to_path_buf();
    let base_path = designer_fixture_path().join(COMMON_MODULE);
    let extension_path = extension_root.join(COMMON_MODULE);
    let mut db = RootDatabaseImpl::new();
    db.set_all_config_paths(
        vec![(None, designer_fixture_path()), (Some("X".to_string()), extension_root)],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    let base_file = FileId::from_raw(1);
    let extension_file = FileId::from_raw(2);
    let mut file_set = vfs::FileSet::default();
    file_set.insert(base_file, VfsPath::new(base_path.to_string_lossy().to_string()));
    file_set.insert(extension_file, VfsPath::new(extension_path.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(base_file, SourceRootId(0));
    db.set_file_source_root(extension_file, SourceRootId(0));
    db.set_file_text(base_file, base);
    db.set_file_text(extension_file, extension);
    let target = ide_db::effective_target(&db, extension_file)
        .expect("an extension module with &ИзменениеИКонтроль pairs to its base");
    let result = hir::infer_effective(&db, target);
    let mut fields = Vec::new();
    let mut methods = Vec::new();
    for (_, diag) in &result.diagnostics {
        match diag {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                fields.push(field_name.as_str().to_string());
            }
            InferenceDiagnostic::UnresolvedMethodCall { method_name, .. } => {
                methods.push(method_name.as_str().to_string());
            }
            _ => {}
        }
    }
    (fields, methods)
}

/// The sibling that reads the call lives in the extension too: only changed bodies publish
/// diagnostics of the woven module.
const CONSUMER: &str = "&ИзменениеИКонтроль(\"Печать\")\nПроцедура Расш1_Печать(Сбор)\n#Вставка\n\tВладелец = Получить(Сбор);\n\tВес = Владелец.НетТакогоРеквизита;\n\tВладелец.НетТакогоМетода();\n#КонецВставки\nКонецПроцедуры\n";
const PRINT_BASE: &str = "\nПроцедура Печать(Сбор) Экспорт\nКонецПроцедуры\n";

const KNOWN_BASE_BODY: &str = "Функция Получить(Объект) Экспорт\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
const OPEN_BASE_BODY: &str = "Функция Получить(Объект) Экспорт\n\tЕсли Объект = Неопределено Тогда\n\t\tВозврат Справочники.Справочник1.ПустаяСсылка();\n\tКонецЕсли;\n\tВозврат Объект;\nКонецФункции\n";

#[test]
fn a_changed_body_with_an_unknown_return_opens_the_woven_call() {
    let changed = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Вставка\n\tЕсли Объект <> Неопределено Тогда\n\t\tВозврат Объект;\n\tКонецЕсли;\n#КонецВставки\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
    let (fields, methods) = effective_misses(
        &format!("{KNOWN_BASE_BODY}{PRINT_BASE}"),
        &format!("{changed}\n{CONSUMER}"),
    );
    assert!(
        fields.is_empty(),
        "a field read through a changed open result is reported: {fields:?}"
    );
    assert!(
        methods.is_empty(),
        "a method called through a changed open result is reported: {methods:?}"
    );
}

#[test]
fn a_changed_body_with_only_known_returns_still_closes_the_woven_call() {
    let changed = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Вставка\n\tЕсли Объект <> Неопределено Тогда\n\t\tВозврат Справочники.Справочник1.ПустаяСсылка();\n\tКонецЕсли;\n#КонецВставки\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
    let (fields, methods) = effective_misses(
        &format!("{KNOWN_BASE_BODY}{PRINT_BASE}"),
        &format!("{changed}\n{CONSUMER}"),
    );
    assert_eq!(fields, ["НетТакогоРеквизита"]);
    assert_eq!(methods, ["НетТакогоМетода"]);
}

#[test]
fn a_changed_body_decides_over_an_open_base_body() {
    let changed = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n\tЕсли Объект = Неопределено Тогда\n\t\tВозврат Справочники.Справочник1.ПустаяСсылка();\n\tКонецЕсли;\n#Удаление\n\tВозврат Объект;\n#КонецУдаления\n#Вставка\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\n#КонецВставки\nКонецФункции\n";
    let (fields, methods) = effective_misses(
        &format!("{OPEN_BASE_BODY}{PRINT_BASE}"),
        &format!("{changed}\n{CONSUMER}"),
    );
    assert_eq!(fields, ["НетТакогоРеквизита"]);
    assert_eq!(methods, ["НетТакогоМетода"]);
}

#[test]
fn recursion_through_a_local_does_not_latch_provisional_unknown() {
    use hir::DefDatabase;

    let (db, file_id) = setup(
        r#"Функция Глубже(Н) Экспорт
	Если Н = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Рез = Глубже(Н - 1);
	Возврат Рез;
КонецФункции

Процедура Тест() Экспорт
	А = Глубже(2).НетПоля;
	Глубже(2).НетМетода();
КонецПроцедуры
"#,
        None,
    );
    let id = db
        .symbol_tree(hir::ModuleId::new(file_id))
        .find_method(&hir::Name::new("Глубже"))
        .unwrap()
        .id;
    let _ = db.infer_method(hir::MethodIdInput::new(&db, id));
    let result = db.infer(file_id);
    let mut fields = Vec::new();
    let mut methods = Vec::new();
    for (_, diag) in &result.diagnostics {
        match diag {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                fields.push(field_name.as_str().to_string());
            }
            InferenceDiagnostic::UnresolvedMethodCall { method_name, .. } => {
                methods.push(method_name.as_str().to_string());
            }
            _ => {}
        }
    }
    assert_eq!(fields, ["НетПоля"]);
    assert_eq!(methods, ["НетМетода"]);
}

#[test]
fn dead_preproc_returns_do_not_open_the_result() {
    assert_reported(
        r#"Функция ДатьПрепроц(П) Экспорт
#Если Сервер И Не Сервер Тогда
	Возврат П;
#КонецЕсли
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Тест(П) Экспорт
	А = ДатьПрепроц(П).НетПоля1;
	ДатьПрепроц(П).НетМетода1();
КонецПроцедуры
"#,
        &["НетПоля1"],
        &["НетМетода1"],
    );

    let nested_dead = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Вставка\n#Если Сервер Тогда\n#Если Не Сервер Тогда\n\tВозврат Объект;\n#КонецЕсли\n#КонецЕсли\n#КонецВставки\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
    assert_eq!(
        effective_misses(
            &format!("{KNOWN_BASE_BODY}{PRINT_BASE}"),
            &format!("{nested_dead}\n{CONSUMER}")
        ),
        (vec!["НетТакогоРеквизита".to_string()], vec!["НетТакогоМетода".to_string()])
    );
}

#[test]
fn exact_type_check_keeps_field_method_copy_and_chain_checks_active() {
    assert_reported(
        r#"Функция Дать(П) Экспорт
	Если П = Неопределено Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Х = Дать(П);
	Если ТипЗнч(Х) = Тип("СправочникСсылка.Справочник1") Тогда
		А = Х.НетПоля;
		Х.НетМетода();
		Копия = Х;
		Б = Копия.НетПоляКопии;
		В = Х.Ссылка.НетПоляЦепочки;
	КонецЕсли;
КонецПроцедуры
"#,
        &["НетПоля", "НетПоляКопии", "НетПоляЦепочки"],
        &["НетМетода"],
    );
}

#[test]
fn for_each_loop_rebinds_variable_instead_of_inheriting_prior_open_value() {
    assert_reported(
        r#"Функция Дать(П) Экспорт
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Описание = Дать(П);
	Для Каждого Описание Из Метаданные.Справочники Цикл
		А = Описание.ПредопределенныеЗначения;
	КонецЦикла;
КонецПроцедуры
"#,
        &["ПредопределенныеЗначения"],
        &[],
    );
}

#[test]
fn condition_header_sees_open_local_result() {
    assert_silent(
        r#"Функция Дать(П) Экспорт
	Если П = Неопределено Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Х = Дать(П);
	Если Х.ЕстьДоступ() Тогда
		А = 1;
	КонецЕсли;
КонецПроцедуры
"#,
    );
}

#[test]
fn open_receiver_stay_silent_on_common_module_dispatch_and_chain() {
    let common = r#"Функция ДатьСсылку() Экспорт
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции
"#;
    let text = r#"Функция Выбор(П) Экспорт
	Если П = Неопределено Тогда
		Возврат ПервыйОбщийМодуль;
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Выбор(П).Проверить();
	А = Выбор(П).ДатьСсылку().Вес;
КонецПроцедуры
"#;
    assert_eq!(misses_with(text, Some(common)), (Vec::<String>::new(), Vec::<String>::new()));
}

#[test]
fn discarded_missing_metadata_doc_does_not_close_open_body() {
    assert_silent(
        r#"// Возвращаемое значение:
//  СправочникСсылка.НетТакогоСправочника - значение.
Функция Дать(П) Экспорт
	Если П = Неопределено Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	А = Дать(П).Вес;
КонецПроцедуры
"#,
    );
}

#[test]
fn all_reachable_local_preproc_overloads_contribute_to_openness() {
    assert_silent(
        r#"#Если Сервер Тогда
Функция Дать(П) Экспорт
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции
#Иначе
Функция Дать(П) Экспорт
	Возврат П;
КонецФункции
#КонецЕсли

Процедура Тест(П) Экспорт
	А = Дать(П).Вес;
КонецПроцедуры
"#,
    );
}

#[test]
fn unicode_case_variants_match_local_openness() {
    assert_silent(
        "Функция Дать(П) Экспорт\n\tЕсли П = Неопределено Тогда\n\t\tВозврат Справочники.Справочник1.ПустаяСсылка();\n\tКонецЕсли;\n\tВозврат П;\nКонецФункции\n\nПроцедура Тест(П) Экспорт\n\t\u{039F}\u{03A3} = Дать(П);\n\t\u{03BF}\u{03C3}.ЕстьДоступ();\nКонецПроцедуры\n",
    );
}

#[test]
fn effective_documented_changed_method_stays_closed() {
    let base = format!(
        "// Возвращаемое значение:\n//  СправочникСсылка.Справочник1 - владелец.\n{KNOWN_BASE_BODY}{PRINT_BASE}"
    );
    let open_get = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Вставка\n\tЕсли Объект <> Неопределено Тогда\n\t\tВозврат Объект;\n\tКонецЕсли;\n#КонецВставки\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
    assert_eq!(
        effective_misses(&base, &format!("{open_get}\n{CONSUMER}")),
        (vec!["НетТакогоРеквизита".to_string()], vec!["НетТакогоМетода".to_string()])
    );
}

#[test]
fn heterogeneous_ternary_return_keeps_result_open() {
    assert_silent(
        r#"Функция Дать(Режим) Экспорт
	Если Режим = 0 Тогда
		Возврат Справочники.Справочник1.ПустаяСсылка();
	КонецЕсли;
	Возврат ?(Режим = 1, Новый Структура("Вес", 1), Справочники.Справочник1.ПустаяСсылка());
КонецФункции

Процедура Тест() Экспорт
	А = Дать(1).Вес;
КонецПроцедуры
"#,
    );
}

#[test]
fn tautological_preproc_branch_in_effective_module_stays_open() {
    let changed = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Вставка\n\tЕсли Объект <> Неопределено Тогда\n#Если Сервер Или Не Сервер Тогда\n\t\tВозврат Объект;\n#КонецЕсли\n\tКонецЕсли;\n#КонецВставки\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\nКонецФункции\n";
    let (fields, methods) = effective_misses(
        &format!("{KNOWN_BASE_BODY}{PRINT_BASE}"),
        &format!("{changed}\n{CONSUMER}"),
    );
    assert!(fields.is_empty(), "fields: {fields:?}");
    assert!(methods.is_empty(), "methods: {methods:?}");
}

#[test]
fn container_type_check_does_not_close_element_read() {
    assert_silent(
        r#"// Возвращаемое значение:
//  Массив из СправочникСсылка.Справочник1 - ссылки.
Функция Ссылки()
	Результат = Новый Массив;
	Результат.Добавить(Справочники.Справочник1.ПустаяСсылка());
	Возврат Результат;
КонецФункции

Функция Дать(П) Экспорт
	Если П = Неопределено Тогда
		Возврат Ссылки();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Х = Дать(П);
	Если ТипЗнч(Х) = Тип("Массив") Тогда
		А = Х[0].Вес;
	КонецЕсли;
КонецПроцедуры
"#,
    );
}

#[test]
fn loop_variable_overwritten_before_read_stays_closed() {
    assert_reported(
        r#"Функция Дать(Список) Экспорт
	Для Каждого Элем Из Список Цикл
		Элем = Справочники.Справочник1.ПустаяСсылка();
		Возврат Элем;
	КонецЦикла;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Тест(Список) Экспорт
	А = Дать(Список).НетПоля;
КонецПроцедуры
"#,
        &["НетПоля"],
        &[],
    );
}

#[test]
fn long_copy_chain_stays_open() {
    let mut s = String::from(
        "Функция Дать(П) Экспорт\n\tЕсли П = Неопределено Тогда\n\t\tВозврат Справочники.Справочник1.ПустаяСсылка();\n\tКонецЕсли;\n\tХ0 = П;\n",
    );
    for i in 1..=20 {
        s.push_str(&format!("\tХ{i} = Х{};\n", i - 1));
    }
    s.push_str("\tВозврат Х20;\nКонецФункции\n\nПроцедура Тест() Экспорт\n\tА = Дать(Новый Структура(\"Вес\", 1)).Вес;\nКонецПроцедуры\n");
    assert_silent(&s);
}

#[test]
fn for_each_fresh_variable_without_prior_assignment_keeps_result_open() {
    assert_silent(
        r#"Функция Дать(Список) Экспорт
	Для Каждого Элем Из Список Цикл
		Возврат Элем;
	КонецЦикла;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Функция ДатьУсловно(Список, Заменить) Экспорт
	Для Каждого Элем Из Список Цикл
		Если Заменить Тогда
			Элем = Справочники.Справочник1.ПустаяСсылка();
		КонецЕсли;
		Возврат Элем;
	КонецЦикла;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Тест() Экспорт
	М = Новый Массив;
	М.Добавить(Новый Структура("Вес", 1));
	А = Дать(М).Вес;
	Б = ДатьУсловно(М, Ложь).Вес;
КонецПроцедуры
"#,
    );
}

#[test]
fn structure_type_check_does_not_close_field_projection() {
    assert_silent(
        r#"// Возвращаемое значение:
//   Структура:
//    * Владелец - СправочникСсылка.Справочник1 - владелец.
Функция Шаблон()
	Возврат Новый Структура("Владелец", Справочники.Справочник1.ПустаяСсылка());
КонецФункции

Функция Дать(П) Экспорт
	Если П = Неопределено Тогда
		Возврат Шаблон();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест() Экспорт
	Х = Дать(Новый Структура("Владелец", Новый Структура("Вес", 1)));
	Если ТипЗнч(Х) = Тип("Структура") Тогда
		А = Х.Владелец.Вес;
	КонецЕсли;
КонецПроцедуры
"#,
    );
}

#[test]
fn cyclic_loop_assignments_finish_linearly() {
    let (fields, methods) = misses(
        r#"Функция СтатусЗаявки(История) Экспорт
	Статус = "Новая";
	Для Каждого Событие Из История Цикл
		Если Событие.Код = 1 Тогда Статус = ?(Событие.Успех, "Принята", Статус);
		ИначеЕсли Событие.Код = 2 Тогда Статус = ?(Событие.Успех, "Проверена", Статус);
		ИначеЕсли Событие.Код = 3 Тогда Статус = ?(Событие.Успех, "Согласована", Статус);
		ИначеЕсли Событие.Код = 4 Тогда Статус = ?(Событие.Успех, "Подписана", Статус);
		ИначеЕсли Событие.Код = 5 Тогда Статус = ?(Событие.Успех, "Отправлена", Статус);
		ИначеЕсли Событие.Код = 6 Тогда Статус = ?(Событие.Успех, "Получена", Статус);
		ИначеЕсли Событие.Код = 7 Тогда Статус = ?(Событие.Успех, "Оплачена", Статус);
		ИначеЕсли Событие.Код = 8 Тогда Статус = ?(Событие.Успех, "Исполнена", Статус);
		ИначеЕсли Событие.Код = 9 Тогда Статус = ?(Событие.Успех, "Отменена", Статус);
		ИначеЕсли Событие.Код = 10 Тогда Статус = ?(Событие.Успех, "Закрыта", Статус);
		КонецЕсли;
	КонецЦикла;
	Возврат Статус;
КонецФункции
"#,
    );
    assert!(fields.is_empty());
    assert!(methods.is_empty());
}

#[test]
fn changed_body_returning_only_unknown_stays_open() {
    let changed = "&ИзменениеИКонтроль(\"Получить\")\nФункция Расш1_Получить(Объект)\n#Удаление\n\tВозврат Справочники.Справочник1.ПустаяСсылка();\n#КонецУдаления\n#Вставка\n\tВозврат Объект;\n#КонецВставки\nКонецФункции\n";
    assert_eq!(
        effective_misses(
            &format!("{KNOWN_BASE_BODY}{PRINT_BASE}"),
            &format!("{changed}\n{CONSUMER}"),
        ),
        (Vec::<String>::new(), Vec::<String>::new())
    );
}

#[test]
fn loop_variable_overwritten_in_same_branch_before_read_stays_closed() {
    assert_reported(
        r#"Функция Дать(Список, Флаг) Экспорт
	Для Каждого Элем Из Список Цикл
		Если Флаг Тогда
			Элем = Справочники.Справочник1.ПустаяСсылка();
			Возврат Элем;
		КонецЕсли;
	КонецЦикла;
	Возврат Справочники.Справочник1.ПустаяСсылка();
КонецФункции

Процедура Тест(Список) Экспорт
	А = Дать(Список, Истина).НетПоля;
КонецПроцедуры
"#,
        &["НетПоля"],
        &[],
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn value_table_row_type_check_does_not_close_column_projection() {
    assert_reported(
        r#"Функция ПолучитьЗакрытуюСтроку() Экспорт
	Зап = Новый Запрос("ВЫБРАТЬ Ссылка КАК Владелец ИЗ Справочник.Справочник1");
	ТЗ = Зап.Выполнить().Выгрузить();
	Для Каждого Стр Из ТЗ Цикл
		Возврат Стр;
	КонецЦикла;
КонецФункции

Функция ПолучитьСтроку(П) Экспорт
	Если П = Неопределено Тогда
		Возврат ПолучитьЗакрытуюСтроку();
	КонецЕсли;
	Возврат П;
КонецФункции

Процедура Тест(П) Экспорт
	Стр = ПолучитьСтроку(П);
	Если ТипЗнч(Стр) = Тип("СтрокаТаблицыЗначений") Тогда
		А = Стр.Владелец.Вес;
	КонецЕсли;
	Закрытая = ПолучитьЗакрытуюСтроку();
	Если ТипЗнч(Закрытая) = Тип("СтрокаТаблицыЗначений") Тогда
		Б = Закрытая.Владелец.НетПоля;
	КонецЕсли;
КонецПроцедуры
"#,
        &["НетПоля"],
        &[],
    );
}
