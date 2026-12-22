use expect_test::{expect, Expect};
use hir::{Builders, DefDatabase, HirDatabase, ModuleId, Type, TypeId};
use ide::{Analysis, CompletionItem};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use test_fixture::Fixture;
use vfs::{FileId, FileSet};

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
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn projection_fields_visible_via_hir_type_accessors() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выборка;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    let ty = var_ty(&db, file_id, "выборка").expect("выборка must be inferred");
    let type_facade = Type::from_id(&db, file_id, ty);
    assert!(type_facade.is_query_projection(), "is_query_projection must return true");
    let fields =
        type_facade.projection_fields().expect("projection_fields must surface the column slice");
    assert_eq!(fields.len(), 1, "single-column SELECT yields one projection field");
    assert_eq!(fields[0].0.as_str(), "Имя");
    assert_eq!(fields[0].1, db.string(None, false));
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn projection_fields_surface_in_enumerate_fields() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя, 42 КАК Цена");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выборка;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    let ty = var_ty(&db, file_id, "выборка").expect("выборка must be inferred");
    let type_facade = Type::from_id(&db, file_id, ty);
    let fields = type_facade.fields();
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.contains(&"Имя"),
        "enumerate_fields must include projection column `Имя`, got {names:?}",
    );
    assert!(
        names.contains(&"Цена"),
        "enumerate_fields must include projection column `Цена`, got {names:?}",
    );
    let projection_columns: Vec<_> =
        fields.iter().filter(|f| matches!(f.name.as_str(), "Имя" | "Цена")).collect();
    for col in &projection_columns {
        assert!(col.is_readonly, "projection column `{}` must be read-only", col.name.as_str());
    }
}

#[test]
fn structure_literal_keys_surface_in_enumerate_fields() {
    let fixture = r#"//- /test.bsl
Функция Построить()
    Пар = Новый Структура("Город, Индекс");
    Пар.Вставить("Улица");
    Возврат Пар;
КонецФункции

Функция Тест()
    Стр = Построить();
    Возврат Стр;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    // The enriched typed structure flows out of `Построить()` and is stored on the caller's local.
    let ty = var_ty(&db, file_id, "стр").expect("стр must be inferred");
    let fields = Type::from_id(&db, file_id, ty).fields();
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    for key in ["Город", "Индекс", "Улица"] {
        assert!(
            names.contains(&key),
            "enumerate_fields must include literal key `{key}`, got {names:?}"
        );
    }
    for f in fields.iter().filter(|f| matches!(f.name.as_str(), "Город" | "Индекс" | "Улица"))
    {
        assert!(!f.is_readonly, "structure key `{}` must be mutable", f.name.as_str());
    }
}

#[test]
fn structure_key_reseed_after_insert_uses_source_order_last_wins() {
    // `Цена` is written by an insert (Число) and then by a later re-seed (Строка). Source order
    // must win, so the value type is the re-seed's Строка — not the earlier insert's Число.
    let fixture = r#"//- /test.bsl
Функция Построить()
    Стр = Новый Структура;
    Стр.Вставить("Цена", 5);
    Стр = Новый Структура("Цена", "x");
    Возврат Стр;
КонецФункции

Функция Тест()
    Р = Построить();
    Возврат Р;
КонецФункции
"#;
    let (db, file_id) = setup(fixture);
    let ty = var_ty(&db, file_id, "р").expect("р must be inferred");
    let fields = Type::from_id(&db, file_id, ty).fields();
    let price = fields.iter().find(|f| f.name.as_str() == "Цена").expect("key `Цена` present");
    assert_eq!(
        price.ty,
        db.string(None, false),
        "later re-seed (Строка) must win over the earlier insert (Число)",
    );
}

fn hover_baseline_setup(fixture_text: &str) -> (Analysis, FileId, u32) {
    let abs_idx = fixture_text.find("$0").expect("fixture must contain $0 cursor marker");
    let prefix = &fixture_text[..abs_idx];
    let last_header_start = prefix.rfind("//- ").expect("cursor must be inside a //- file");
    let header_end =
        prefix[last_header_start..].find('\n').expect("//- header must end with newline")
            + last_header_start;
    let path_line = &prefix[last_header_start + 4..header_end];
    let file_offset_in_prefix = header_end + 1;
    let cursor_in_file = (abs_idx - file_offset_in_prefix) as u32;
    let cleaned = fixture_text.replacen("$0", "", 1);

    let fixture = Fixture::parse(&cleaned);
    let mut db = RootDatabaseImpl::new();
    let source_root_id = SourceRootId(0);
    let mut file_set = FileSet::default();
    for (file_id, file) in &fixture.files {
        file_set.insert(*file_id, file.path.clone());
    }
    db.set_source_root(source_root_id, SourceRoot::new_local(file_set));
    for (file_id, file) in &fixture.files {
        db.set_file_source_root(*file_id, source_root_id);
        db.set_file_text(*file_id, &file.content);
    }
    let test_file = fixture
        .files
        .iter()
        .find(|(_, f)| f.path.as_path().to_string_lossy().ends_with(path_line))
        .map(|(id, _)| *id)
        .expect("cursor-bearing file not found");
    (Analysis::from_database(db), test_file, cursor_in_file)
}

fn check_hover_contains(fixture: &str, expected_substring: Expect) {
    let (analysis, file_id, offset) = hover_baseline_setup(fixture);
    let hover = analysis
        .hover(file_id, offset, ide::Locale::Ru)
        .expect("hover must produce a result for projection-typed receivers");
    expected_substring.assert_eq(extract_fields_line(&hover.markup).as_str());
}

fn extract_fields_line(markup: &str) -> String {
    markup
        .lines()
        .find(|line| line.starts_with("**Поля:**"))
        .map(|line| line.to_string())
        .unwrap_or_default()
}

fn complete(fixture: &str) -> Vec<CompletionItem> {
    let (analysis, file_id, offset) = hover_baseline_setup(fixture);
    analysis.completions(file_id, offset, None, ide::Locale::Ru)
}

#[test]
fn hover_on_literal_structure_lists_keys_as_typed_fields() {
    let (analysis, file_id, offset) = hover_baseline_setup(
        r#"//- /test.bsl
Функция Построить()
    Пар = Новый Структура("Город, Индекс", "Москва", 101);
    Возврат Пар;
КонецФункции

Функция Тест()
    Стр = Построить();
    Возврат Ст$0р;
КонецФункции
"#,
    );
    let hover =
        analysis.hover(file_id, offset, ide::Locale::Ru).expect("hover must produce a result");
    let fields = extract_fields_line(&hover.markup);
    assert!(
        fields.contains("Город"),
        "hover fields block must list structure key `Город`; got markup:\n{}",
        hover.markup
    );
    assert!(fields.contains("Индекс"), "hover fields block must list key `Индекс`; got: {fields}");
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn completion_on_projection_selection_lists_columns_and_platform_members() {
    let items = complete(
        r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя, 42 КАК Цена");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выборка.$0;
КонецФункции
"#,
    );
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"Имя"),
        "projection column `Имя` must appear in completion, got {labels:?}",
    );
    assert!(
        labels.contains(&"Цена"),
        "projection column `Цена` must appear in completion, got {labels:?}",
    );
    assert!(
        labels.contains(&"Следующий"),
        "platform method `Следующий` must still appear in completion, got {labels:?}",
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn completion_on_inline_query_union_receiver_lists_projection_columns() {
    let items = complete(
        r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя");
    Возврат ЗапросОбъект.Выполнить().Выбрать().$0;
КонецФункции
"#,
    );
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"Имя"),
        "inline union receiver must preserve projection column completion, got {labels:?}",
    );
    assert!(
        labels.contains(&"Следующий"),
        "inline union receiver must preserve selection platform methods, got {labels:?}",
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_inline_query_union_receiver_field_renders_type() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя");
    Возврат ЗапросОбъект.Выполнить().Выбрать().Им$0я;
КонецФункции
"#;
    let (analysis, file_id, offset) = hover_baseline_setup(fixture);
    let hover = analysis
        .hover(file_id, offset, ide::Locale::Ru)
        .expect("hover must resolve the inline projection field");
    assert!(
        hover.markup.contains("Строка") || hover.markup.contains("String"),
        "hover on inline union receiver field must render string type, got: {}",
        hover.markup,
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_projection_none_omits_fields_block() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    Текст = ПолучитьТекстЗапроса();
    ЗапросОбъект = Новый Запрос(Текст);
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выб$0орка;
КонецФункции
"#;
    let (analysis, file_id, offset) = hover_baseline_setup(fixture);
    let hover = analysis
        .hover(file_id, offset, ide::Locale::Ru)
        .expect("hover must produce a result for projection-less selections");
    assert!(
        !hover.markup.contains("**Поля:**"),
        "projection-less selection must not surface a fields block — got: {markup}",
        markup = hover.markup,
    );
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_projection_selection_lists_field_names() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ""abc"" КАК Имя");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выб$0орка;
КонецФункции
"#;
    check_hover_contains(fixture, expect!["**Поля:** Имя: Строка"]);
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_projection_selection_renders_cast_precision_and_scale() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Число(15, 2)) КАК Цена");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выб$0орка;
КонецФункции
"#;
    check_hover_contains(fixture, expect!["**Поля:** Цена: Число(15, 2)"]);
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_projection_selection_renders_cast_string_length() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ВЫРАЗИТЬ("""" КАК Строка(50)) КАК Имя");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выб$0орка;
КонецФункции
"#;
    check_hover_contains(fixture, expect!["**Поля:** Имя: Строка(50)"]);
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_iteration_row_from_batched_helper_renders_cast_precision() {
    let fixture = r#"//- /test.bsl
Функция ПолучитьТЗ() Экспорт
    Зап = Новый Запрос;
    Зап.Текст = "ВЫБРАТЬ 1 КАК X ПОМЕСТИТЬ ВТ; ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Число(15, 2)) КАК Цена ИЗ ВТ КАК ВТ";
    Возврат Зап.Выполнить().Выгрузить();
КонецФункции

Функция Тест()
    Для Каждого Стр Из ПолучитьТЗ() Цикл
        Возврат Ст$0р;
    КонецЦикла;
КонецФункции
"#;
    check_hover_contains(fixture, expect!["**Поля:** Цена: Число(15, 2)"]);
}

#[test]
#[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
fn hover_on_projection_selection_renders_cast_precision_only_number() {
    let fixture = r#"//- /test.bsl
Функция Тест()
    ЗапросОбъект = Новый Запрос("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Число(15)) КАК Сумма");
    Выборка = ЗапросОбъект.Выполнить().Выбрать();
    Возврат Выб$0орка;
КонецФункции
"#;
    check_hover_contains(fixture, expect!["**Поля:** Сумма: Число(15)"]);
}

#[test]
fn nested_query_result_selection_preserves_projection_across_levels_and_ide_surfaces() {
    let fixture = r#"//- /test.bsl
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ
    | 1 КАК Количество,
    | ""группа"" КАК Группа
    |ИТОГИ СУММА(Количество) ПО Группа";
    Группы = Запрос.Выполнить().Выбрать(ОбходРезультатаЗапроса.ПоГруппировкам);
    Пока Группы.Следующий() Цикл
        Строки = Группы.Выбрать();
        Пока Строки.Следующий() Цикл
            Значение = Строки.Количество;
            Неизвестное = Строки.НеизвестнаяКолонка;
            Строки.Количество = 2;
            Строки.НеизвестнаяКолонка = 3;
            Детали = Строки.Select();
            Значение3 = Детали.Количество;
            Группа3 = Детали.Группа;
        КонецЦикла;
    КонецЦикла;
КонецПроцедуры
"#;
    let (db, file_id) = setup(fixture);
    assert_eq!(var_ty(&db, file_id, "значение"), Some(db.number(None, None)));
    assert_eq!(var_ty(&db, file_id, "значение3"), Some(db.number(None, None)));
    assert_eq!(var_ty(&db, file_id, "группа3"), Some(db.string(None, false)));
    assert!(
        var_ty(&db, file_id, "неизвестное").is_none_or(|t| t == db.unknown()),
        "unknown column must stay Unknown, not Any or a guessed type, got {:?}",
        var_ty(&db, file_id, "неизвестное"),
    );

    for var_name in ["строки", "детали"] {
        let ty = var_ty(&db, file_id, var_name).expect("nested selection must be inferred");
        let facade = Type::from_id(&db, file_id, ty);
        assert!(facade.is_query_projection(), "{var_name} must carry query projection");
        let fields = facade.projection_fields().expect("projection fields present");
        let pairs: Vec<(&str, TypeId)> = fields.iter().map(|(n, t)| (n.as_str(), *t)).collect();
        assert_eq!(
            pairs,
            vec![("Количество", db.number(None, None)), ("Группа", db.string(None, false))],
            "{var_name} projection drifted",
        );
    }

    // Read-only field diagnostic fires on known projection column, not on unknown column.
    let readonly_fields: Vec<String> = db
        .infer(file_id)
        .diagnostics
        .iter()
        .filter_map(|(_, d)| match d {
            hir::InferenceDiagnostic::ReadOnlyPropertyAssignment { field_name, .. } => {
                Some(field_name.as_str().to_owned())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        readonly_fields,
        vec!["Количество".to_owned()],
        "only known projection column must trigger read-only assignment diagnostic",
    );

    // Completion on nested selection lists columns with types and excludes unknown column.
    let items = complete(
        r#"//- /test.bsl
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ
    | 1 КАК Количество,
    | ""группа"" КАК Группа
    |ИТОГИ СУММА(Количество) ПО Группа";
    Группы = Запрос.Выполнить().Выбрать(ОбходРезультатаЗапроса.ПоГруппировкам);
    Пока Группы.Следующий() Цикл
        Строки = Группы.Выбрать();
        Знач = Строки.$0;
    КонецЦикла;
КонецПроцедуры
"#,
    );
    let group_item = items
        .iter()
        .find(|i| i.label == "Группа")
        .expect("completion on nested selection must list `Группа`");
    assert!(
        group_item.detail.as_deref().is_some_and(|d| d.contains("Строка")),
        "completion detail for `Группа` must show Строка, got {:?}",
        group_item.detail,
    );
    assert!(
        items.iter().any(|i| i.label == "Количество"),
        "completion on nested selection must list `Количество`",
    );
    assert!(
        !items.iter().any(|i| i.label == "НеизвестнаяКолонка"),
        "unknown column must not appear in completion",
    );

    // Hover on 2nd-level selection renders the full column list.
    check_hover_contains(
        r#"//- /test.bsl
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ
    | 1 КАК Количество,
    | ""группа"" КАК Группа
    |ИТОГИ СУММА(Количество) ПО Группа";
    Группы = Запрос.Выполнить().Выбрать(ОбходРезультатаЗапроса.ПоГруппировкам);
    Строки = Группы.Выбрать();
    Возврат Стр$0оки;
КонецПроцедуры
"#,
        expect!["**Поля:** Количество: Число, Группа: Строка"],
    );
}

#[test]
fn nested_selection_from_bsldoc_preserves_columns_and_unions_on_levels_two_and_three() {
    let fixture = r#"//- /test.bsl
// Параметры:
//   Группы - ВыборкаИзРезультатаЗапроса:
//     * Количество - Число
//     * Группа - Строка, Неопределено
Процедура Тест(Группы)
    Строки = Группы.Выбрать();
    Детали = Строки.Выбрать();
    Значение2 = Строки.Количество;
    Значение3 = Детали.Количество;
    Группа3 = Детали.Группа;
    НетПоля = Детали.НеизвестнаяКолонка;
КонецПроцедуры
"#;
    let (db, file_id) = setup(fixture);
    assert_eq!(var_ty(&db, file_id, "значение2"), Some(db.number(None, None)));
    assert_eq!(var_ty(&db, file_id, "значение3"), Some(db.number(None, None)));
    assert_eq!(
        var_ty(&db, file_id, "группа3"),
        Some(db.union(vec![db.string(None, false), db.undefined()])),
        "union column type must survive nested Выбрать()",
    );
    assert!(
        var_ty(&db, file_id, "нетполя").is_none_or(|t| t == db.unknown()),
        "unknown column must stay Unknown, got {:?}",
        var_ty(&db, file_id, "нетполя"),
    );

    // Return-value BSLDoc with nested QueryResult column (models nested tabular section):
    // `.Товары.Выбрать()` yields an unprojected selection rather than inheriting parent columns.
    let return_doc_fixture = r#"//- /test.bsl
// Возвращаемое значение:
//   ВыборкаИзРезультатаЗапроса:
//     * Количество - Число
//     * Товары - РезультатЗапроса
Функция ПолучитьВыборку()
    Возврат Неопределено;
КонецФункции

Процедура ТестВозврата()
    Группы = ПолучитьВыборку();
    Детали = Группы.Выбрать().Выбрать();
    Кол = Детали.Количество;
    СтрокиТоваров = Группы.Товары.Выбрать();
    Утечка = СтрокиТоваров.Количество;
КонецПроцедуры
"#;
    let (db, file_id) = setup(return_doc_fixture);
    assert_eq!(var_ty(&db, file_id, "кол"), Some(db.number(None, None)));
    let nested_ts_ty =
        var_ty(&db, file_id, "строкитоваров").expect("nested QueryResult.Выбрать must infer");
    assert!(
        Type::from_id(&db, file_id, nested_ts_ty).projection_fields().is_none(),
        "nested tabular-section QueryResult.Выбрать must stay unprojected",
    );
    assert!(
        var_ty(&db, file_id, "утечка").is_none_or(|t| t == db.unknown()),
        "parent selection columns must not leak into nested QueryResult.Выбрать()",
    );

    let items = complete(
        r#"//- /test.bsl
// Параметры:
//   Группы - ВыборкаИзРезультатаЗапроса:
//     * Количество - Число
//     * Группа - Строка
Процедура Тест(Группы)
    Детали = Группы.Выбрать().Выбрать();
    Х = Детали.$0;
КонецПроцедуры
"#,
    );
    assert!(items.iter().any(|i| i.label == "Количество"));
    assert!(items.iter().any(|i| i.label == "Группа"));
    assert!(!items.iter().any(|i| i.label == "НеизвестнаяКолонка"));
}

#[test]
fn nested_selection_negative_controls_unknown_batch_and_recursive_rebind() {
    // Unknown query text keeps nested selection without projection.
    let unknown_fixture = r#"//- /test.bsl
Функция Тест(Текст)
    Запрос = Новый Запрос(Текст);
    Группы = Запрос.Выполнить().Выбрать();
    Строки = Группы.Выбрать();
    Возврат Ст$0роки;
КонецФункции
"#;
    let (analysis, file_id, offset) = hover_baseline_setup(unknown_fixture);
    let hover = analysis.hover(file_id, offset, ide::Locale::Ru).expect("hover resolves");
    assert!(
        !hover.markup.contains("**Поля:**"),
        "unknown query text must leave nested selection incomplete, got: {}",
        hover.markup,
    );

    // Batch query isolation: nested selection of query 0 must not gain fields of query 1.
    let batch_fixture = r#"//- /test.bsl
Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Первая; ВЫБРАТЬ ""x"" КАК Вторая");
    Пакет = Запрос.ВыполнитьПакет();
    Строки = Пакет[0].Выбрать().Выбрать();
    А = Строки.Первая;
    Б = Строки.Вторая;
КонецПроцедуры
"#;
    let (db, file_id) = setup(batch_fixture);
    assert_eq!(var_ty(&db, file_id, "а"), Some(db.number(None, None)));
    assert!(
        var_ty(&db, file_id, "б").is_none_or(|t| t == db.unknown()),
        "column from another query in the batch must not leak into nested selection, got {:?}",
        var_ty(&db, file_id, "б"),
    );

    // Recursive selection rebind terminates with the exact same interned TypeId.
    let recursive_fixture = r#"//- /test.bsl
Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Количество");
    Выборка = Запрос.Выполнить().Выбрать();
    Пока Выборка.Следующий() Цикл
        Выборка = Выборка.Выбрать();
    КонецЦикла;
    Значение = Выборка.Количество;
КонецПроцедуры
"#;
    let (db, file_id) = setup(recursive_fixture);
    assert_eq!(var_ty(&db, file_id, "значение"), Some(db.number(None, None)));
}

#[test]
fn nested_selection_is_assignable_to_nominal_param_and_preserves_unions_and_unknown_arms() {
    // Projected nested selection satisfies both nominal `Неопределено, ВыборкаИзРезультатаЗапроса`
    // and BSLDoc-projected `ВыборкаИзРезультатаЗапроса: * Код - Число` (ignoring raw_sdbl_types).
    let call_fixture = r#"//- /test.bsl
// Параметры:
//   Данные - Неопределено, ВыборкаИзРезультатаЗапроса
// Возвращаемое значение:
//   Число
Функция ПрочитатьНоминал(Данные)
    Возврат 1;
КонецФункции

// Параметры:
//   Данные - ВыборкаИзРезультатаЗапроса:
//     * код - Число
// Возвращаемое значение:
//   Число
Функция ПрочитатьСхему(Данные)
    Возврат 1;
КонецФункции

Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Код");
    Группы = Запрос.Выполнить().Выбрать();
    ИтогНоминал = ПрочитатьНоминал(Группы.Выбрать());
    ИтогСхема = ПрочитатьСхему(Группы.Выбрать());
КонецПроцедуры
"#;
    let (db, file_id) = setup(call_fixture);
    assert_eq!(var_ty(&db, file_id, "итогноминал"), Some(db.number(None, None)));
    assert_eq!(var_ty(&db, file_id, "итогсхема"), Some(db.number(None, None)));

    // Unresolvable alternative (`ОпределяемыйТип.Цена`) must not narrow column to `Null`.
    let unknown_arm_fixture = r#"//- /test.bsl
// Параметры:
//   Строки - ВыборкаИзРезультатаЗапроса:
//     * Цена - ОпределяемыйТип.Цена, Null
Процедура Тест(Строки)
    Стоимость = Строки.Выбрать().Цена;
КонецПроцедуры
"#;
    let (db, file_id) = setup(unknown_arm_fixture);
    assert_ne!(
        var_ty(&db, file_id, "стоимость"),
        Some(db.null()),
        "unresolved alternative must not narrow selection column to Null",
    );

    // Multiple documented selection return schemas merge into one intersected projection
    // so read, hover, and completion all see `Число | Строка`.
    let multi_schema_fixture = r#"//- /test.bsl
// Возвращаемое значение:
//   - ВыборкаИзРезультатаЗапроса - числовые коды:
//     * Код - Число
//   - ВыборкаИзРезультатаЗапроса - текстовые коды:
//     * Код - Строка
Функция Получить()
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    ЗначениеКода = Получить().Выбрать().Код;
КонецПроцедуры
"#;
    let (db, file_id) = setup(multi_schema_fixture);
    assert_eq!(
        var_ty(&db, file_id, "значениекода"),
        Some(db.union(vec![db.number(None, None), db.string(None, false)])),
    );
    let completion_items = complete(&multi_schema_fixture.replace(
        "ЗначениеКода = Получить().Выбрать().Код;",
        "Строки = Получить().Выбрать(); ЗначениеКода = Строки.$0;",
    ));
    let code_item =
        completion_items.iter().find(|i| i.label == "Код").expect("merged `Код` must complete");
    let detail = code_item.detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("Число") && detail.contains("Строка"),
        "completion detail for merged column must include both types, got: {detail:?}",
    );

    // Unknown arm across two documented selection schemas must not narrow to the known arm.
    let multi_unknown_fixture = r#"//- /test.bsl
// Возвращаемое значение:
//   - ВыборкаИзРезультатаЗапроса - определяемый тип:
//     * Код - ОпределяемыйТип.Цена
//   - ВыборкаИзРезультатаЗапроса - текстовые коды:
//     * Код - Строка
Функция Получить()
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    ЗначениеКода = Получить().Выбрать().Код;
КонецПроцедуры
"#;
    let (db, file_id) = setup(multi_unknown_fixture);
    assert!(
        var_ty(&db, file_id, "значениекода").is_none_or(|t| t == db.unknown()),
        "unknown arm in one documented selection schema must not narrow merged column, got {:?}",
        var_ty(&db, file_id, "значениекода"),
    );

    // Bare unprojected selection alongside a typed selection keeps the slot unprojected.
    let bare_and_typed_fixture = r#"//- /test.bsl
// Возвращаемое значение:
//   - ВыборкаИзРезультатаЗапроса - произвольные колонки
//   - ВыборкаИзРезультатаЗапроса - числовые коды:
//     * Код - Число
Функция Получить()
    Возврат Неопределено;
КонецФункции

Процедура Тест()
    ЗначениеКода = Получить().Выбрать().Код;
КонецПроцедуры
"#;
    let (db, file_id) = setup(bare_and_typed_fixture);
    assert!(
        var_ty(&db, file_id, "значениекода").is_none_or(|t| t == db.unknown()),
        "bare selection alternative must prevent narrowing to the other arm's columns, got {:?}",
        var_ty(&db, file_id, "значениекода"),
    );

    // Case-insensitive duplicate column bullets in one BSLDoc selection merge into one column.
    let dup_cols_fixture = r#"//- /test.bsl
// Параметры:
//   Группы - ВыборкаИзРезультатаЗапроса:
//     * Код - Число
//     * код - Строка
Процедура Тест(Группы)
    Строки = Группы.Выбрать();
    Значение = Строки.код;
КонецПроцедуры
"#;
    let (db, file_id) = setup(dup_cols_fixture);
    let sel_ty = var_ty(&db, file_id, "строки").expect("selection inferred");
    let fields = Type::from_id(&db, file_id, sel_ty).projection_fields().expect("fields present");
    assert_eq!(fields.len(), 1, "duplicate column names must merge into one field: {fields:?}");
    assert_eq!(
        var_ty(&db, file_id, "значение"),
        Some(db.union(vec![db.number(None, None), db.string(None, false)])),
    );

    // Unknown column in one union return branch must not narrow to the concrete other branch.
    let union_unknown_fixture = r#"//- /test.bsl
// Параметры:
//   Первая - ВыборкаИзРезультатаЗапроса:
//     * Код - ОпределяемыйТип.Цена
//   Вторая - ВыборкаИзРезультатаЗапроса:
//     * Код - Строка
Функция Вариант(Флаг, Первая, Вторая)
    Если Флаг Тогда
        Возврат Первая;
    КонецЕсли;
    Возврат Вторая;
КонецФункции

Процедура Тест(Флаг, А, Б)
    Итог = Вариант(Флаг, А, Б).Выбрать().Код;
КонецПроцедуры
"#;
    let (db, file_id) = setup(union_unknown_fixture);
    assert!(
        var_ty(&db, file_id, "итог").is_none_or(|t| t == db.unknown()),
        "Unknown column on one union arm must not narrow to String, got {:?}",
        var_ty(&db, file_id, "итог"),
    );

    // Partial BSLDoc selection projections stay assignable across producer and consumer.
    let partial_projection_fixture = r#"//- /test.bsl
// Возвращаемое значение:
//   ВыборкаИзРезультатаЗапроса:
//     * Код - Число
Функция Получить()
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Код, 2 КАК Цена");
    Возврат Запрос.Выполнить().Выбрать();
КонецФункции

// Параметры:
//   Строки - ВыборкаИзРезультатаЗапроса:
//     * Цена - Число
// Возвращаемое значение:
//   Число
Функция Прочитать(Строки)
    Возврат 1;
КонецФункции

Процедура Тест()
    Итог = Прочитать(Получить());
КонецПроцедуры
"#;
    let (db, file_id) = setup(partial_projection_fixture);
    assert_eq!(var_ty(&db, file_id, "итог"), Some(db.number(None, None)));
}
