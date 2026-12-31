//! A module variable read in one body has the type the assignments in the other bodies of its
//! module give it. The type is known only while every assignment is: one that cannot be read,
//! a by-reference argument, an export or `Выполнить` leaves the variable with no type, so
//! nothing read through it is reported.

use hir::{
    DefDatabase, DefWithBodyId, Expr, HirDatabase, InferenceDiagnostic, MethodId, MethodIdInput,
    ModuleId, Name, TypeKernelDb, TypeKind, UnresolvedMethodKind,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use std::path::PathBuf;
use std::sync::Arc;
use vfs::{FileId, VfsPath};

const OBJECT_MODULE: &str = "DataProcessors/ТестоваяОбработка/Ext/ObjectModule.bsl";
const TEXT_FILE: FileId = FileId::from_raw(1);

fn designer_fixture_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer"))
}

fn setup(text: &str) -> RootDatabaseImpl {
    let mut db = RootDatabaseImpl::new();
    let mut file_set = vfs::FileSet::default();
    let path = designer_fixture_path().join(OBJECT_MODULE);
    file_set.insert(TEXT_FILE, VfsPath::new(path.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(TEXT_FILE, SourceRootId(0));
    db.set_file_text(TEXT_FILE, text);
    db.set_all_config_paths(vec![(None, designer_fixture_path())], None);
    db
}

fn method(db: &RootDatabaseImpl, name: &str) -> MethodId {
    db.symbol_tree(ModuleId::new(TEXT_FILE)).find_method(&Name::new(name)).expect("a method").id
}

/// The type `variable` has where `reader` reads it first.
fn type_read_in(db: &RootDatabaseImpl, reader: &str, variable: &str) -> TypeKind {
    let id = method(db, reader);
    let body = db.method_body_ref(MethodIdInput::new(db, id));
    let read = body
        .exprs_iter()
        .find_map(|(expr, node)| match node {
            Expr::Path(name) if name.as_str() == variable => Some(expr),
            _ => None,
        })
        .expect("the method reads the variable");
    db.lookup_type(db.type_of_expr(TEXT_FILE, DefWithBodyId::Method(id.local_id), read)).clone()
}

/// The type of `Перем Общая` where the method `Читатель` reads it.
fn shared_type(text: &str) -> TypeKind {
    type_read_in(&setup(text), "Читатель", "Общая")
}

/// The names of the fields and methods reported as missing; a method with another verdict than
/// an absent one is named with that verdict.
fn misses_in(db: &RootDatabaseImpl) -> Vec<String> {
    misses_of(db.infer(TEXT_FILE).diagnostics.iter().map(|(_, diag)| diag))
}

fn misses_of<'a>(diagnostics: impl Iterator<Item = &'a InferenceDiagnostic>) -> Vec<String> {
    diagnostics
        .filter_map(|diag| match diag {
            InferenceDiagnostic::UnresolvedField { field_name, .. } => {
                Some(field_name.as_str().to_string())
            }
            InferenceDiagnostic::UnresolvedMethodCall { method_name, kind, .. } => {
                Some(match kind {
                    UnresolvedMethodKind::MethodNotFound => method_name.as_str().to_string(),
                    kind => format!("{}: {kind:?}", method_name.as_str()),
                })
            }
            _ => None,
        })
        .collect()
}

const READER: &str = "\nПроцедура Читатель() Экспорт\n\tОбщая.НетТакогоМетода();\nКонецПроцедуры\n";

fn assert_unknown(text: &str) {
    let text = format!("{text}{READER}");
    let db = setup(&text);
    let found = type_read_in(&db, "Читатель", "Общая");
    assert!(matches!(found, TypeKind::Unknown), "expected no type, got {found:?} for:\n{text}");
    let misses = misses_in(&db);
    assert!(
        !misses.iter().any(|miss| miss.starts_with("НетТакогоМетода")),
        "a miss through an unknown variable: {misses:?} for:\n{text}"
    );
}

fn assert_array(text: &str) {
    let text = format!("{text}{READER}");
    let db = setup(&text);
    let found = type_read_in(&db, "Читатель", "Общая");
    assert!(matches!(found, TypeKind::Array(_)), "expected an array, got {found:?} for:\n{text}");
    assert_eq!(misses_in(&db), ["НетТакогоМетода"], "for:\n{text}");
}

#[test]
fn a_query_selection_assigned_in_one_method_is_typed_in_another() {
    let db = setup(
        r#"Перем Другая, ВыборкаСтатусов;

Процедура ПодготовитьДанные() Экспорт
	Запрос = Новый Запрос;
	Запрос.Текст = "ВЫБРАТЬ 1 КАК Поле";
	Результаты = Запрос.ВыполнитьПакет();
	ВыборкаСтатусов = Результаты[0].Выбрать();
КонецПроцедуры

Процедура ОбработатьДанные() Экспорт
	ВыборкаСтатусов.Сбросить();
	Пока ВыборкаСтатусов.Следующий() Цикл
		Значение = ВыборкаСтатусов.Поле;
		Вложенная = ВыборкаСтатусов.Выбрать();
	КонецЦикла;
	ВыборкаСтатусов.Следущий();
КонецПроцедуры
"#,
    );
    let found = type_read_in(&db, "ОбработатьДанные", "ВыборкаСтатусов");
    assert!(matches!(found, TypeKind::QueryResultSelection(_)), "got {found:?}");
    assert_eq!(misses_in(&db), ["Следущий"]);
}

#[test]
fn agreeing_assignments_keep_the_type_and_a_reset_does_not_open_it() {
    assert_array(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
	Общая.Добавить(1);
КонецПроцедуры
Процедура Вторая() Экспорт
	Общая = Новый Массив;
	Общая.Добавить(\"строка\");
КонецПроцедуры
Процедура Сбросить() Экспорт
	Общая = Неопределено;
КонецПроцедуры
",
    );
}

#[test]
fn different_assignments_are_joined() {
    let text = "Перем Общая;
Процедура Первая(Условие) Экспорт
	Общая = ?(Условие, Новый Массив, Новый Соответствие);
КонецПроцедуры
Процедура Вторая() Экспорт
	Общая = Новый Запрос;
КонецПроцедуры
Процедура Читатель() Экспорт
	Копия = Общая;
КонецПроцедуры
";
    let TypeKind::Union(arms) = shared_type(text) else {
        panic!("the assignments give different types");
    };
    assert_eq!(arms.len(), 3, "{arms:?}");
}

#[test]
fn an_assignment_of_an_unknown_value_leaves_no_type() {
    for value in ["Значение", "Значение.Поле", "НеизвестнаяФункция(Значение)", "Вернуть(Значение)"]
    {
        assert_unknown(&format!(
            "Перем Общая;
Функция Вернуть(Данные)
	Возврат Данные;
КонецФункции
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Вторая(Значение) Экспорт
	Общая = {value};
КонецПроцедуры
"
        ));
    }
}

#[test]
fn a_value_unknown_on_one_path_leaves_no_type() {
    assert_unknown(
        "Перем Общая;
Процедура Первая(Значение) Экспорт
	Данные = Значение;
	Если Данные = Неопределено Тогда
		Данные = Новый Массив;
	КонецЕсли;
	Общая = Данные;
КонецПроцедуры
",
    );
}

#[test]
fn a_variable_with_no_assignment_has_no_type() {
    assert_unknown("Перем Общая;\n");
}

#[test]
fn an_argument_the_callee_may_write_back_leaves_no_type() {
    let text = |passing: &str| {
        format!(
            "Перем Общая;
Процедура Заполнить({passing}Данные)
	Данные = 1;
КонецПроцедуры
Процедура Первая() Экспорт
	Общая = Новый Массив;
	Заполнить(Общая);
КонецПроцедуры
"
        )
    };
    assert_unknown(&text(""));
    assert_array(&text("Знач "));
}

#[test]
fn writes_that_name_no_value_leave_no_type() {
    let array = "Процедура Первая() Экспорт\n\tОбщая = Новый Массив;\nКонецПроцедуры\n";
    // Another module may assign an exported variable.
    assert_unknown(&format!("Перем Общая Экспорт;\n{array}"));
    for write in [
        "Выполнить(Код);",
        "Для Общая = 1 По 3 Цикл\n\tКонецЦикла;",
        "Для Каждого Общая Из Код Цикл\n\tКонецЦикла;",
        "ЭтотОбъект.Общая = Код;",
    ] {
        assert_unknown(&format!(
            "Перем Общая;\n{array}Процедура Вторая(Код) Экспорт\n\t{write}\nКонецПроцедуры\n"
        ));
    }
}

#[test]
fn a_name_the_body_declares_is_not_the_module_variable() {
    assert_array(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Вторая(Значение) Экспорт
	Перем Общая;
	Общая = Значение;
КонецПроцедуры
Процедура Третья(Общая) Экспорт
	Общая = 1;
КонецПроцедуры
",
    );
    let shadowed = shared_type(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Читатель(Общая) Экспорт
	Копия = Общая;
КонецПроцедуры
",
    );
    assert!(!matches!(shadowed, TypeKind::Array(_)), "a parameter was typed as the variable");
}

#[test]
fn keys_added_to_a_structure_elsewhere_are_not_reported() {
    let db = setup(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Структура(\"Первый\", 1);
КонецПроцедуры
Процедура Дополнить() Экспорт
	Общая.Вставить(\"Второй\", 2);
КонецПроцедуры
Процедура Читатель() Экспорт
	Копия = Общая.Второй;
КонецПроцедуры
",
    );
    let found = type_read_in(&db, "Читатель", "Общая");
    assert!(matches!(found, TypeKind::Structure(_)), "got {found:?}");
    let misses = misses_in(&db);
    assert!(misses.is_empty(), "{misses:?}");
}

#[test]
fn a_function_that_reads_the_variable_it_gives_a_value_to_does_not_loop() {
    assert_unknown(
        "Перем Общая;
Функция Следующая()
	Возврат Общая;
КонецФункции
Процедура Первая() Экспорт
	Общая = Следующая();
КонецПроцедуры
",
    );
    assert_array(
        "Перем Общая;
// Возвращаемое значение:
//  Массив - накопленные строки.
Функция Следующая()
	Возврат Общая;
КонецФункции
Процедура Первая() Экспорт
	Общая = Следующая();
КонецПроцедуры
",
    );
}

#[test]
fn module_level_code_assigns_the_variable_too() {
    // The module-level code stands after the methods.
    let text = |value: &str| format!("Перем Общая;\n{READER}\nОбщая = {value};\n");
    let array = setup(&text("Новый Массив"));
    assert!(matches!(type_read_in(&array, "Читатель", "Общая"), TypeKind::Array(_)));
    assert_eq!(misses_in(&array), ["НетТакогоМетода"]);
    let unknown = setup(&text("НеизвестнаяФункция()"));
    assert!(matches!(type_read_in(&unknown, "Читатель", "Общая"), TypeKind::Unknown));
}

#[test]
fn an_assignment_no_environment_compiles_does_not_count() {
    let text = |condition: &str| {
        format!(
            "Перем Общая;
Процедура Первая(Значение) Экспорт
	Общая = Новый Массив;
#Если {condition} Тогда
	Общая = Значение;
#КонецЕсли
КонецПроцедуры
"
        )
    };
    assert_array(&text("Сервер И Не Сервер"));
    assert_unknown(&text("Сервер"));
}

#[test]
fn a_check_of_the_runtime_type_decides_over_the_assignments() {
    let db = setup(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = ЭтотОбъект;
КонецПроцедуры
Процедура Читатель() Экспорт
	Если ТипЗнч(Общая) = Тип(\"Структура\") Тогда
		Первая();
		Общая.НетТакогоМетода();
	КонецЕсли;
КонецПроцедуры
",
    );
    let misses = misses_in(&db);
    assert!(misses.is_empty(), "{misses:?}");
}

#[test]
fn an_edit_of_the_assigned_value_reaches_the_reader_and_other_edits_do_not() {
    let text = |value: &str, other: &str| {
        format!(
            "Перем Общая;
Процедура Первая() Экспорт
	Общая = {value};
	Другое = {other};
КонецПроцедуры
{READER}"
        )
    };
    let mut db = setup(&text("Новый Массив", "1"));
    let reader = method(&db, "Читатель");
    let before = db.infer_method(MethodIdInput::new(&db, reader));
    assert_eq!(misses_in(&db), ["НетТакогоМетода"]);

    db.set_file_text(TEXT_FILE, &text("Новый Массив", "2"));
    let after = db.infer_method(MethodIdInput::new(&db, reader));
    assert!(Arc::ptr_eq(&before, &after), "an edit that keeps the type re-inferred the reader");

    db.set_file_text(TEXT_FILE, &text("НеизвестнаяФункция()", "2"));
    assert!(matches!(type_read_in(&db, "Читатель", "Общая"), TypeKind::Unknown));
    assert!(misses_in(&db).is_empty());

    db.set_file_text(TEXT_FILE, &text("Новый Соответствие", "2"));
    assert!(matches!(type_read_in(&db, "Читатель", "Общая"), TypeKind::Map(_)));
}

#[test]
fn completion_offers_the_members_of_the_assigned_type() {
    let text = "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Читатель() Экспорт
	Общая.$0
КонецПроцедуры
";
    let offset = text.find("$0").expect("a cursor") as u32;
    let analysis = ide::Analysis::from_database(setup(&text.replace("$0", "")));
    let items = analysis.completions(TEXT_FILE, offset, None, ide::Locale::Ru);
    assert!(
        items.iter().any(|item| item.label == "ВГраница"),
        "{:?}",
        items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn hover_shows_the_assigned_type_at_a_read() {
    let hover_after_assigning = |value: &str| {
        let text = format!(
            "Перем Общая;
Процедура Первая() Экспорт
	Общая = {value};
КонецПроцедуры
Процедура Читатель() Экспорт
	Копия = Общая;
КонецПроцедуры
"
        );
        let offset = text.rfind("Общая").expect("a read") as u32;
        ide::Analysis::from_database(setup(&text))
            .hover(TEXT_FILE, offset, ide::Locale::Ru)
            .expect("hover on a module variable")
            .markup
    };
    let known = hover_after_assigning("Новый Массив");
    assert!(known.contains("Перем Общая") && known.contains("Массив"), "{known}");
    let unknown = hover_after_assigning("НеизвестнаяФункция()");
    assert!(!unknown.contains("Массив"), "{unknown}");
}

#[test]
fn an_assignment_a_syntax_error_may_have_lost_proves_no_member_absent() {
    let text = format!(
        "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Вторая(Значение) Экспорт
	Для Каждого Из Значение Цикл
		Общая = Значение;
	КонецЦикла;
КонецПроцедуры
{READER}"
    );
    let db = setup(&text);
    assert!(matches!(type_read_in(&db, "Читатель", "Общая"), TypeKind::Array(_)));
    let misses = misses_in(&db);
    assert!(misses.is_empty(), "{misses:?}");
}

/// What the woven module of an extension that changes `Печать` of the base module reports.
fn woven_misses(base: &str, extension: &str) -> Vec<String> {
    let extension_dir = stdx::test_temp::tempdir().unwrap();
    let extension_root = extension_dir.path().to_path_buf();
    let base_path = designer_fixture_path().join(OBJECT_MODULE);
    let extension_path = extension_root.join(OBJECT_MODULE);
    let mut db = RootDatabaseImpl::new();
    db.set_all_config_paths(
        vec![(None, designer_fixture_path()), (Some("X".to_string()), extension_root)],
        Some(bsl_metadata::ExtensionScope::InfoBase),
    );
    let extension_file = FileId::from_raw(2);
    let mut file_set = vfs::FileSet::default();
    file_set.insert(TEXT_FILE, VfsPath::new(base_path.to_string_lossy().to_string()));
    file_set.insert(extension_file, VfsPath::new(extension_path.to_string_lossy().to_string()));
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    db.set_file_source_root(TEXT_FILE, SourceRootId(0));
    db.set_file_source_root(extension_file, SourceRootId(0));
    db.set_file_text(TEXT_FILE, base);
    db.set_file_text(extension_file, extension);
    let target = ide_db::effective_target(&db, extension_file)
        .expect("an extension module with &ИзменениеИКонтроль pairs to its base");
    misses_of(hir::infer_effective(&db, target).diagnostics.iter().map(|(_, diag)| diag))
}

#[test]
fn a_changed_method_reads_the_variable_with_the_assignments_of_the_woven_module() {
    let base = "Перем Общая;
Процедура Подготовить(Значение) Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Печать() Экспорт
КонецПроцедуры
";
    let reader = "&ИзменениеИКонтроль(\"Печать\")
Процедура Расш1_Печать()
#Вставка
	Общая.НетТакогоМетода();
#КонецВставки
КонецПроцедуры
";
    assert_eq!(woven_misses(base, reader), ["НетТакогоМетода"]);

    let changed_writer = "&ИзменениеИКонтроль(\"Подготовить\")
Процедура Расш1_Подготовить(Значение)
#Удаление
	Общая = Новый Массив;
#КонецУдаления
#Вставка
	Общая = Значение;
#КонецВставки
КонецПроцедуры
";
    let misses = woven_misses(base, &format!("{reader}{changed_writer}"));
    assert!(misses.is_empty(), "the replaced assignment still types the variable: {misses:?}");

    let own_writer = "&После(\"Подготовить\")
Процедура Расш1_Подготовить(Значение)
	Общая = Значение;
КонецПроцедуры
";
    let misses = woven_misses(base, &format!("{reader}{own_writer}"));
    assert!(misses.is_empty(), "an assignment of the extension was not counted: {misses:?}");
}

#[test]
fn a_documented_metadata_return_is_not_trusted_without_verifying_the_body() {
    assert_unknown(
        "Перем Общая;
// Возвращаемое значение:
//  СправочникСсылка.Контрагенты - ссылка.
Функция Получить(Значение)
	Возврат Значение;
КонецФункции
Процедура Первая(Значение) Экспорт
	Общая = Получить(Значение);
КонецПроцедуры
",
    );
}

#[test]
fn a_by_ref_parameter_written_through_an_alias_leaves_no_type() {
    assert_unknown(
        "Перем Общая;
Процедура Заполнить(Первый, Второй) Экспорт
	Первый = Новый Массив;
	Второй = 1;
	Общая = Первый;
КонецПроцедуры
",
    );
    assert_unknown(
        "Перем Общая;
Процедура Заполнить(Первый, Второй) Экспорт
	Первый = \"а\";
	Второй = 1;
	Общая = Макс(Первый, Первый);
КонецПроцедуры
",
    );
    assert_unknown(
        "Перем Общая;
Процедура Заполнить(Первый, Второй) Экспорт
	Первый = Новый СписокЗначений;
	Если ТипЗнч(Первый) = Тип(\"СписокЗначений\") Тогда
		Второй = Новый ТаблицаЗначений;
		Общая = Первый.Скопировать();
	КонецЕсли;
КонецПроцедуры
",
    );
    assert_unknown(
        "Перем Общая;
Процедура Заполнить(Первый, Второй) Экспорт
	Общая = Новый Массив;
	Если ТипЗнч(Общая) = Тип(\"Массив\") Тогда
		Второй = Новый ТаблицаЗначений;
		Общая = Общая.Скопировать();
	КонецЕсли;
КонецПроцедуры
",
    );
    assert_array(
        "Перем Общая;
Процедура Заполнить(Знач Первый, Второй) Экспорт
	Первый = Новый Массив;
	Второй = 1;
	Общая = Первый;
КонецПроцедуры
",
    );
}

#[test]
fn a_call_on_an_unproven_receiver_leaves_no_type_even_when_one_branch_preserves_the_argument() {
    assert_unknown(
        "Перем Общая;
Процедура Заполнить(Знач Данные) Экспорт
	Данные = 1;
КонецПроцедуры
Процедура Первая(Условие, Приемник) Экспорт
	Общая = Новый Массив;
	Если Условие Тогда
		Приемник = ЭтотОбъект;
	КонецЕсли;
	Приемник.Заполнить(Общая);
КонецПроцедуры
",
    );
    assert_array(
        "Перем Общая;
Процедура Заполнить(Знач Данные) Экспорт
	Данные = 1;
КонецПроцедуры
Процедура Первая() Экспорт
	Общая = Новый Массив;
	Приемник = ЭтотОбъект;
	Приемник.Заполнить(Общая);
КонецПроцедуры
",
    );
}

#[test]
fn a_query_batch_result_keeps_its_array_kind_without_fixed_element_types() {
    let db = setup(
        r#"Перем Общая;

Процедура Подготовить() Экспорт
	Запрос = Новый Запрос;
	Запрос.Текст = "ВЫБРАТЬ 1 КАК Поле";
	Общая = Запрос.ВыполнитьПакет();
КонецПроцедуры

Процедура Изменить() Экспорт
	Общая[0] = Новый Массив;
КонецПроцедуры

Процедура Читатель() Экспорт
	Первый = Общая[0];
	Первый.НетТакогоМетода();
	Общая.НетТакогоМетодаМассива();
КонецПроцедуры
"#,
    );
    assert!(matches!(type_read_in(&db, "Читатель", "Общая"), TypeKind::Array(_)));
    assert_eq!(misses_in(&db), ["НетТакогоМетодаМассива"]);
}

#[test]
fn lost_writes_stay_open_through_a_local_copy_a_return_and_argument_diagnostics() {
    let base = "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Функция Данные() Экспорт
	Возврат Общая;
КонецФункции
Процедура Читатель() Экспорт
	Копия = Общая;
	Копия.НетТакогоМетода();
	Данные().НетТакогоМетода();
	Часть1 = Лев(\"абвгде\", Общая);
	Часть2 = Лев(\"абвгде\", Копия);
КонецПроцедуры
";
    let with_syntax_error = format!(
        "{base}Процедура Вторая(Значение) Экспорт
	Для Каждого Из Значение Цикл
		Общая = Значение;
	КонецЦикла;
КонецПроцедуры
"
    );
    let broken = setup(&with_syntax_error);
    assert!(misses_in(&broken).is_empty(), "misses: {:?}", misses_in(&broken));
    let arg_diags = hir::file_arg_diagnostics(&broken, TEXT_FILE);
    assert!(arg_diags.is_empty(), "arg diagnostics through lost writes: {arg_diags:?}");

    let clean = setup(base);
    let clean_arg_diags = hir::file_arg_diagnostics(&clean, TEXT_FILE);
    assert!(
        clean_arg_diags
            .iter()
            .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })),
        "without lost writes, passing the array as Лев's length should report TypeMismatch: {clean_arg_diags:?}"
    );
}

#[test]
fn lost_writes_suppress_arg_diagnostics_for_returned_values_receivers_and_arithmetic() {
    let broken_body = "Процедура Вторая(Значение) Экспорт
	Для Каждого Из Значение Цикл
		Общая = Значение;
	КонецЦикла;
КонецПроцедуры
";

    // Caller reads only through a function returning the lost-write variable (no direct read).
    let via_return = "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Функция Данные() Экспорт
	Возврат Общая;
КонецФункции
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", Данные());
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(&format!("{via_return}{broken_body}")), TEXT_FILE)
        .is_empty());
    assert!(!hir::file_arg_diagnostics(&setup(via_return), TEXT_FILE).is_empty());

    // Method signature / arity selected from a lost-write receiver must not fire MismatchedArgCount.
    let via_receiver = "Перем Общая;
Процедура Первая() Экспорт
	Общая = Новый Массив;
КонецПроцедуры
Процедура Читатель() Экспорт
	Общая.Добавить(1, \"Строка\");
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(&format!("{via_receiver}{broken_body}")), TEXT_FILE)
        .is_empty());
    assert!(hir::file_arg_diagnostics(&setup(via_receiver), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::MismatchedArgCount { .. })));

    // Arithmetic over a lost-write variable stays open for argument checks, while a string
    // concatenation with a literal prefix and an ordinary untyped parameter stays closed.
    let via_arith = "Перем Общая;
Процедура Первая() Экспорт
	Общая = \"строка\";
КонецПроцедуры
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", Общая + 1);
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(&format!("{via_arith}{broken_body}")), TEXT_FILE)
        .is_empty());
    assert!(hir::file_arg_diagnostics(&setup(via_arith), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let closed_concat = "Функция Подпись(Суффикс) Экспорт
	Возврат \"код:\" + Суффикс;
КонецФункции
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", Подпись(\"А\"));
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(closed_concat), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let local_prefix_concat = closed_concat.replace(
        "Возврат \"код:\" + Суффикс;",
        "Префикс = \"код:\";\n\tВозврат Префикс + Суффикс;",
    );
    assert!(hir::file_arg_diagnostics(&setup(&local_prefix_concat), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let chained_prefix_concat = closed_concat.replace(
        "Возврат \"код:\" + Суффикс;",
        "Префикс = \"код:\" + \"-\";\n\tВозврат Префикс + Суффикс;",
    );
    assert!(hir::file_arg_diagnostics(&setup(&chained_prefix_concat), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let documented_prefix_concat = format!(
        "// Возвращаемое значение:\n//  Строка - префикс.\nФункция Префикс() Экспорт\n\tВозврат \"код:\";\nКонецФункции\n{}",
        closed_concat.replace("\"код:\" + Суффикс", "Префикс() + Суффикс")
    );
    assert!(hir::file_arg_diagnostics(&setup(&documented_prefix_concat), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let normalized_documented_prefix = documented_prefix_concat
        .replace("Строка - префикс.", "Строка, СправочникСсылка.НетТакогоСправочника - префикс.");
    assert!(hir::file_arg_diagnostics(&setup(&normalized_documented_prefix), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    // First-argument-typed builtins (Макс/Мин) preserve openness of their first argument.
    let via_max = via_return
        .replace("Новый Массив", "\"строка\"")
        .replace(", Данные());", ", Макс(Данные(), Данные()));");
    assert!(
        hir::file_arg_diagnostics(&setup(&format!("{via_max}{broken_body}")), TEXT_FILE).is_empty()
    );
    assert!(hir::file_arg_diagnostics(&setup(&via_max), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    // Multiple returns where an earlier concat visits a shared local in a closed prefix
    // must not hide an untyped return of that same local, and an addition whose left operand
    // is untyped on one branch stays open.
    let multi_return = "Перем ПрефиксКода;
Процедура Настроить() Экспорт
	ПрефиксКода = \"код:\";
КонецПроцедуры
Функция Подпись(СФорматом, Вход) Экспорт
	Копия = Вход;
	Если СФорматом Тогда
		Возврат ПрефиксКода + Копия;
	КонецЕсли;
	Возврат Копия;
КонецФункции
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", Подпись(Ложь, 2));
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(multi_return), TEXT_FILE).is_empty());

    let branch_sum = "Перем ПрефиксКода;
Процедура Настроить() Экспорт
	ПрефиксКода = \"код:\";
КонецПроцедуры
Функция ДлинаЧасти(СФорматом, Вход) Экспорт
	Основа = Вход;
	Если СФорматом Тогда
		Основа = ПрефиксКода;
	КонецЕсли;
	Возврат Основа + 1;
КонецФункции
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", ДлинаЧасти(Ложь, 1));
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(branch_sum), TEXT_FILE).is_empty());

    let mixed_lhs_open_rhs = branch_sum
        .replace("Основа = Вход;", "Основа = 1;")
        .replace("Основа + 1;", "Основа + Добавка(Вход);")
        .replace(
            "Функция ДлинаЧасти",
            "Функция Добавка(Знач Аргумент) Экспорт\n\tВозврат Аргумент;\nКонецФункции\nФункция ДлинаЧасти",
        );
    assert!(hir::file_arg_diagnostics(&setup(&mixed_lhs_open_rhs), TEXT_FILE).is_empty());

    // A closed user-call return whose body merged known Number and String writes must not
    // be trusted as a proven string prefix for `+` when the right operand is open.
    let user_call_prefix = "Перем ПрефиксКода;
Процедура Настроить() Экспорт
	ПрефиксКода = \"код:\";
КонецПроцедуры
Функция ВыбратьОснову(СФорматом) Экспорт
	Основа = 1;
	Если СФорматом Тогда
		Основа = ПрефиксКода;
	КонецЕсли;
	Возврат Основа;
КонецФункции
Функция ДлинаЧасти(СФорматом, Вход) Экспорт
	Возврат ВыбратьОснову(СФорматом) + Вход;
КонецФункции
Процедура Читатель() Экспорт
	Часть = Лев(\"абвгде\", ДлинаЧасти(Ложь, 1));
КонецПроцедуры
";
    assert!(hir::file_arg_diagnostics(&setup(user_call_prefix), TEXT_FILE).is_empty());

    // A literal string prefix still reports TypeMismatch even when the right operand has lost writes.
    let literal_prefix_lost_rhs = via_arith.replace("Общая + 1", "\"код:\" + Общая");
    assert!(hir::file_arg_diagnostics(
        &setup(&format!("{literal_prefix_lost_rhs}{broken_body}")),
        TEXT_FILE,
    )
    .iter()
    .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    // Multiple preprocessor overloads where one is documented String and another Number must not
    // be trusted as a proven string prefix for `+`.
    let multi_overload_prefix = "Перем Буфер;
#Если ВнешнееСоединение Тогда
// Возвращаемое значение:
//  Строка - код.
Функция Основа()
	Возврат \"код:\";
КонецФункции
#Иначе
// Возвращаемое значение:
//  Число - индекс.
Функция Основа()
	Возврат 0;
КонецФункции
#КонецЕсли
Функция ИндексВставки(Знач Сдвиг)
	Возврат Основа() + Сдвиг;
КонецФункции
Процедура Подготовить()
	Буфер = Новый Массив;
КонецПроцедуры
#Если Не ВнешнееСоединение Тогда
Процедура Читатель() Экспорт
	Подготовить();
	Буфер.Вставить(ИндексВставки(0), 1);
КонецПроцедуры
#КонецЕсли
";
    assert!(!hir::file_arg_diagnostics(&setup(multi_overload_prefix), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    let multi_overload_reconciled = multi_overload_prefix
        .replace("Число - индекс.", "Строка, СправочникСсылка.НетТакогоСправочника - индекс.");
    assert!(!hir::file_arg_diagnostics(&setup(&multi_overload_reconciled), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));

    // Cyclic reaching definitions that revisit an in-progress cycle member from a sibling branch
    // before an open call terminates the root must not falsely cache that cycle member as closed.
    let cyclic_open_walk = "Перем Буфер;
Процедура Подготовить()
	Буфер = Новый Массив;
КонецПроцедуры
Функция Дать(Знач Текстом, Знач Вход)
	Если Текстом Тогда
		Возврат \"код\";
	КонецЕсли;
	Возврат Вход;
КонецФункции
Процедура Читатель(Знач Флаг, Знач Второй) Экспорт
	Подготовить();
	Пред = \"а\";
	Итог = \"а\";
	Для Шаг = 1 По 4 Цикл
		Копия = Пред;
		Пред = ?(Флаг, Копия, Итог);
		Индекс = Копия;
		Итог = ?(Флаг, ?(Второй, Пред, Индекс), Дать(Ложь, 0));
		Если Шаг >= 3 Тогда
			Буфер.Вставить(Итог, 1);
			Буфер.Вставить(Индекс, 2);
		КонецЕсли;
	КонецЦикла;
КонецПроцедуры
";
    assert!(!hir::file_arg_diagnostics(&setup(cyclic_open_walk), TEXT_FILE)
        .iter()
        .any(|(_, diag)| matches!(diag, InferenceDiagnostic::TypeMismatch { .. })));
}

#[test]
fn a_deep_chain_for_one_variable_does_not_poison_a_shorter_chain_for_another() {
    let mut text = String::from(
        "Перем Другая, Общая;\nПроцедура Подготовить() Экспорт\n\tА0 = Новый Массив;\n",
    );
    for i in 1..=16 {
        text.push_str(&format!("\tА{i} = А{};\n", i - 1));
    }
    text.push_str("\tДругая = А16;\n\tОбщая = А2;\nКонецПроцедуры\n");
    assert_array(&text);
}
