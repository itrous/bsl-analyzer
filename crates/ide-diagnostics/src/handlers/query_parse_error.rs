use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Sql, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    clean_code_attribute: CleanCodeAttribute::Intentional,
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::QueryParseError;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let sdbl_queries = ctx.all_sdbl_in_file();
    let mut diagnostics = Vec::new();

    for (_query_expr_id, query_info) in sdbl_queries.iter() {
        // A piece or a template of a query fails to parse by being one; the platform
        // executes the text assembled from it, which this literal does not hold.
        if query_info.incomplete {
            continue;
        }
        let literal_start = query_info.bsl_literal_range.start();
        for (range_in_literal, err) in &query_info.error_ranges_in_bsl {
            diagnostics.push(Diagnostic {
                code,
                message: err.format_ru(),
                severity: ctx.severity(code),
                range: *range_in_literal + literal_start,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_detects_parse_errors_in_query_texts() {
        let code = r#"ТекстГостей =
"ВЫБРАТЬ СУММА(Брони.Ночей > 3) КАК ДолгиеПребывания
|ИЗ Документ.Бронь КАК Брони";

ТекстБезПолей =
"ВЫБРАТЬ
|ИЗ Справочник.Гости КАК";

ТекстПоЧастям =
"ВЫБРАТЬ Гости.Имя
|ИЗ Справочник.Гости КАК Гости ВНУТРЕННЕЕ СОЕДИНЕНИЕ "
+ "Документ.Бронь КАК Брони ПО Брони.Гость = Гости.Ссылка";

ТекстОборванногоУсловия =
"ВЫБРАТЬ Брони.Номер
|ИЗ Документ.Бронь КАК Брони
|ГДЕ
| Брони.Ночей <";

ТекстПакета =
"ВЫБРАТЬ Брони.Номер
|ПОМЕСТИТЬ ВТ_Брони
|ИЗ Документ.Бронь КАК Брони
|;
|ВЫБРАТЬ ВТ_Брони.Номер
|ИЗ
|";

ТекстВопроса =
"ВЫБРАТЬ номер?";

ТекстПодсказки =
"Чтобы продолжить, выберите номер из списка";

ТекстЗагрузки =
"ВЫБРАТЬ Загрузка.Номер
|ИЗ РегистрНакопления.Загрузка.Обороты(&Начало, &Конец, , (Номер, Тариф) В
| (ВЫБРАТЬ Т.Номер, Т.Тариф ИЗ Справочник.Тарифы КАК Т))";"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
            QueryParseError @ 6:9..6:9
              message: Ожидался список полей выборки после 'ВЫБРАТЬ' / 'SELECT'
              severity: Warning
            QueryParseError @ 7:25..7:25
              message: Ожидался псевдоним источника после 'КАК' / 'AS'
              severity: Warning
            QueryParseError @ 18:16..18:16
              message: Неожиданный конец файла
              severity: Warning
            QueryParseError @ 26:4..26:4
              message: Ожидалось 'идентификатор', встречено конец файла
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_valid_query_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле ИЗ Справочник.Контрагенты";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_predicate_tails_chain_without_a_parse_error() {
        let code = r#"
Процедура Тест()
    ТекстВалюты = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т
        |ГДЕ Т.ПометкаУдаления = ИСТИНА В (ВЫБРАТЬ ПЕРВЫЕ 1 ИСТИНА КАК П ИЗ Справочник.Валюты КАК В1)";
    ТекстВыбора = "ВЫБРАТЬ ВЫБОР КОГДА Х.Ссылка <> ИСТИНА В (ВЫБРАТЬ ПЕРВЫЕ 1 ИСТИНА КАК П ИЗ Справочник.Валюты КАК В1)
        |ТОГДА ИСТИНА КОНЕЦ КАК Поле ИЗ Справочник.Валюты КАК Х";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_a_really_broken_condition_remainder_is_still_reported() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код = 1 2";
КонецПроцедуры
"#;
        let diagnostics =
            crate::test_utils::check_diagnostics_for(code, DiagnosticCode::QueryParseError);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    #[test]
    fn test_incomplete_where() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле ИЗ Таблица ГДЕ Условие >";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:52..3:52
                  message: Неожиданный конец файла
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_incomplete_from() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле ИЗ  ";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:32..3:32
                  message: Ожидалось 'идентификатор', встречено конец файла
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_incomplete_select_with_from() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле ИЗ   ";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:33..3:33
                  message: Ожидалось 'идентификатор', встречено конец файла
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_multiline_incomplete_where() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле
             |ИЗ Таблица
             |ГДЕ Условие >";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 5:28..5:28
                  message: Неожиданный конец файла
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_batch_with_partial_error() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ Поле ИЗ Таблица1;
             |ВЫБРАТЬ Поле2 ИЗ";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 4:31..4:31
                  message: Ожидалось 'идентификатор', встречено конец файла
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_select_constants_without_from() {
        let code = r#"
Процедура Тест()
    ТекстЗапроса = "Выбрать 1 КАК ЧисловаяКонстанта, 2, ""Строка""";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_parameter_as_data_source_no_diagnostic() {
        let code = r#"
Процедура ЗагрузитьЗаезды()
    Текст = "ВЫБРАТЬ
            |    Заезды.Гость КАК Гость,
            |    Заезды.Дата КАК Дата
            |ПОМЕСТИТЬ ВТ_Заезды
            |ИЗ
            |    &ТаблицаЗаездов КАК Заезды
            |;
            |
            |// второй запрос пакета берёт источник из параметра
            |ВЫБРАТЬ
            |    Выезды.Гость КАК Гость,
            |    Выезды.Счёт КАК Счёт
            |ПОМЕСТИТЬ ВТ_Выезды
            |ИЗ
            |    &ТаблицаВыездов КАК Выезды";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_false_positive_complex_query_with_comments() {
        let code = include_str!("fixtures/query_parse_error_complex_valid.bsl");
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_complex_valid_query() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ
             |    Товары.Номенклатура КАК Номенклатура,
             |    ЕСТЬNULL(ПланПродаж.Сумма, 0) КАК СуммаПлан
             |ИЗ
             |    Товары КАК Товары
             |        ЛЕВОЕ СОЕДИНЕНИЕ ПланПродаж
             |        ПО Товары.ID = ПланПродаж.ID";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_trailing_dot_triggers_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ Поле ИЗ Т ГДЕ Поле ССЫЛКА Документ.";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:63..3:64
                  message: Незавершённый путь в ссылке
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_valid_refs_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ Поле ИЗ Т ГДЕ Поле ССЫЛКА Документ.ПриходныйОрдер";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    /// The type name is appended at run time: the platform executes `ССЫЛКА Документ.<Имя>`,
    /// not the literal that ends on the dot.
    #[test]
    fn test_dynamic_query_with_trailing_dot() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ
                   |    Задания.Источник КАК Документ
                   |ИЗ
                   |    РегистрСведений.Задания КАК Задания
                   |ГДЕ
                   |    Задания.Источник ССЫЛКА Документ."+ИмяДокумента+"";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_original_user_query_trailing_dot() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.Источник КАК Документ,
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.ИдентификаторЗадания КАК ИдентификаторЗадания,
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.Дата КАК Дата,
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.ДатаОбработки КАК ДатаОбработки,
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.Обработано КАК Обработано,
                   |    ЗаданияДляПроцессаОбработкиВходногоКонтроля.Ошибка КАК Ошибка
                   |ИЗ
                   |    РегистрСведений.ЗаданияДляПроцессаОбработкиВходногоКонтроля КАК ЗаданияДляПроцессаОбработкиВходногоКонтроля
                   |ГДЕ
                   |    Не ЗаданияДляПроцессаОбработкиВходногоКонтроля.Обработано
                   |    И ЗаданияДляПроцессаОбработкиВходногоКонтроля.Источник ССЫЛКА Документ."+ИмяДокумента+"";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_in_with_multiple_values_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ
                   |    Т.Поле КАК Поле
                   |ИЗ
                   |    Справочник.Таблица КАК Т
                   |ГДЕ
                   |    Т.Статус В (ЗНАЧЕНИЕ(Перечисление.Статусы.Новый), ЗНАЧЕНИЕ(Перечисление.Статусы.Ошибка))";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_complex_query_with_in_values_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ
                   |    ОчередьЗапросовERP.Идентификатор КАК Идентификатор,
                   |    ОчередьЗапросовERP.Публикация КАК Публикация,
                   |    ОчередьЗапросовERP.ОбъектЗапроса КАК ОбъектЗапроса,
                   |    ОчередьЗапросовERP.Параметры КАК Параметры,
                   |    ОчередьЗапросовERP.Статус КАК Статус,
                   |    ОчередьЗапросовERP.Таймштамп КАК Таймштамп,
                   |    ОчередьЗапросовERP.ТекстСообщенияОбОшибке КАК ТекстСообщенияОбОшибке,
                   |    ОчередьЗапросовERP.Попытка КАК Попытка,
                   |    ОчередьЗапросовERP.ДатаОтправки КАК ДатаОтправки
                   |ИЗ
                   |    РегистрСведений.ОчередьЗапросовERP КАК ОчередьЗапросовERP
                   |ГДЕ
                   |    ОчередьЗапросовERP.Статус В (ЗНАЧЕНИЕ(Перечисление.СтатусыОчередиЗапросов.Новый), ЗНАЧЕНИЕ(Перечисление.СтатусыОчередиЗапросов.Ошибка))
                   |    И (ОчередьЗапросовERP.Попытка <= &Попытка
                   |            ИЛИ &Попытка = 0)
                   |    И (ОчередьЗапросовERP.ОбъектЗапроса = &ОбъектЗапроса
                   |            ИЛИ &ВсеОбъекты)
                   |
                   |УПОРЯДОЧИТЬ ПО
                   |    Публикация,
                   |    Таймштамп";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_count_distinct_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ КОЛИЧЕСТВО(РАЗЛИЧНЫЕ Т.Поле) КАК Кол ИЗ Таблица КАК Т";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_user_complex_query_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ
    |    ТаблицаИзменений.РасходныйОрдерНаТовары КАК РасходныйОрдерНаТовары,
    |    ТаблицаИзменений.Склад КАК Склад,
    |    ТаблицаИзменений.Номенклатура КАК Номенклатура,
    |    ТаблицаИзменений.Назначение КАК Назначение,
    |    ТаблицаИзменений.Характеристика КАК Характеристика,
    |    ТаблицаИзменений.Серия КАК Серия,
    |    ТаблицаИзменений.Распоряжение КАК Распоряжение,
    |    СУММА(ТаблицаИзменений.КОформлению) КАК КОформлениюИзменение
    |ПОМЕСТИТЬ ДвиженияИзменение
    |ИЗ
    |    (ВЫБРАТЬ
    |        ДвиженияПередЗаписью.РасходныйОрдерНаТовары КАК РасходныйОрдерНаТовары,
    |        ДвиженияПередЗаписью.Склад КАК Склад,
    |        ДвиженияПередЗаписью.Номенклатура КАК Номенклатура,
    |        ДвиженияПередЗаписью.Характеристика КАК Характеристика,
    |        ДвиженияПередЗаписью.Назначение КАК Назначение,
    |        ДвиженияПередЗаписью.Серия КАК Серия,
    |        ДвиженияПередЗаписью.Распоряжение КАК Распоряжение,
    |        ДвиженияПередЗаписью.КОформлениюПередЗаписью КАК КОформлению
    |    ИЗ
    |        ДвиженияТоварыКОформлениюВнутреннихПотребленийПередЗаписью КАК ДвиженияПередЗаписью
    |
    |    ОБЪЕДИНИТЬ ВСЕ
    |
    |    ВЫБРАТЬ
    |        Таблица.РасходныйОрдерНаТовары,
    |        Таблица.РасходныйОрдерНаТовары.Склад,
    |        Таблица.Номенклатура,
    |        Таблица.Характеристика,
    |        Таблица.Назначение,
    |        Таблица.Серия,
    |        Таблица.Распоряжение,
    |        ВЫБОР
    |            КОГДА Таблица.ВидДвижения = ЗНАЧЕНИЕ(ВидДвиженияНакопления.Приход)
    |                ТОГДА -Таблица.КОформлению
    |            ИНАЧЕ Таблица.КОформлению
    |        КОНЕЦ
    |    ИЗ
    |        РегистрНакопления.ТоварыКОформлениюВнутреннихПотреблений КАК Таблица
    |    ГДЕ
    |        Таблица.Регистратор = &Регистратор) КАК ТаблицаИзменений
    |
    |СГРУППИРОВАТЬ ПО
    |    ТаблицаИзменений.РасходныйОрдерНаТовары,
    |    ТаблицаИзменений.Склад,
    |    ТаблицаИзменений.Номенклатура,
    |    ТаблицаИзменений.Назначение,
    |    ТаблицаИзменений.Характеристика,
    |    ТаблицаИзменений.Серия,
    |    ТаблицаИзменений.Распоряжение
    |
    |ИМЕЮЩИЕ
    |    СУММА(ТаблицаИзменений.КОформлению) <> 0
    |;
    |
    |////////////////////////////////////////////////////////////////////////////////
    |ВЫБРАТЬ
    |    ДвиженияИзменение.Распоряжение КАК ЗВП
    |ИЗ
    |    ДвиженияИзменение КАК ДвиженияИзменение
    |
    |СГРУППИРОВАТЬ ПО
    |    ДвиженияИзменение.Распоряжение
    |;
    |
    |////////////////////////////////////////////////////////////////////////////////
    |УНИЧТОЖИТЬ ДвиженияТоварыКОформлениюВнутреннихПотребленийПередЗаписью";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_valid_subquery_with_bsl_comment_between_lines() {
        let code = r#"
Процедура Тест()
    Запрос = "ВЫБРАТЬ РАЗРЕШЕННЫЕ
    |    Набор.Распоряжение          КАК Распоряжение,
    |    Набор.Номенклатура          КАК Номенклатура,
    |    Набор.Характеристика        КАК Характеристика,
    |    Набор.КодСтроки             КАК КодСтроки,
    |    Набор.Серия                 КАК Серия,
    |    Набор.Склад                 КАК Склад,
    |    СУММА(Набор.Заказано)       КАК Заказано,
    |    СУММА(Набор.КОформлению)    КАК КОформлению,
    |    СУММА(Набор.КПередаче)      КАК КПередаче
    |ПОМЕСТИТЬ ИмяТаблицы
    |ИЗ(
    |    ВЫБРАТЬ
    |        Таблица.Распоряжение          КАК Распоряжение,
    |        Таблица.Номенклатура          КАК Номенклатура,
    |        Таблица.Характеристика        КАК Характеристика,
    |        Таблица.КодСтроки             КАК КодСтроки,
    |        Таблица.Серия                 КАК Серия,
    |        Таблица.Склад                 КАК Склад,
    |        Таблица.ЗаказаноОборот        КАК Заказано,
    |        Таблица.КОформлениюОборот     КАК КОформлению,
    |        Таблица.КПередачеОборот       КАК КПередаче
    |    ИЗ
    |        РегистрНакопления.РаспоряженияНаОтгрузку.Обороты(,,, &ОтборПоИзмерениям) КАК Таблица
    // Комментарий между строками продолжения
    |) КАК Набор
    |
    |СГРУППИРОВАТЬ ПО
    |    Набор.Распоряжение,
    |    Набор.Номенклатура,
    |    Набор.Характеристика,
    |    Набор.КодСтроки,
    |    Набор.Серия,
    |    Набор.Склад";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn test_tabular_part_field_list_no_diagnostic() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос(
        "ВЫБРАТЬ
        |    БлокиНавигации.ВерсияДанных,
        |    БлокиНавигации.ВключатьРеестры,
        |    БлокиНавигации.Заголовок,
        |    БлокиНавигации.ИмяПредопределенныхДанных,
        |    БлокиНавигации.Команды.(
        |        ВспомогательнаяКоманда,
        |        НомерСтроки,
        |        ДополнительныйПоказатель,
        |        ОсновнаяКомандаПоказатель,
        |        СкрытьВЕще,
        |        Ссылка),
        |    БлокиНавигации.Наименование,
        |    БлокиНавигации.НаименованиеЯзык1,
        |    БлокиНавигации.ЗаголовокЯзык1,
        |    БлокиНавигации.ПодсказкаЯзык1,
        |    БлокиНавигации.Подсказка,
        |    БлокиНавигации.ПометкаУдаления,
        |    БлокиНавигации.Предопределенный,
        |    БлокиНавигации.Представление,
        |    БлокиНавигации.Ссылка,
        |    БлокиНавигации.Условие,
        |    ЕСТЬNULL(НастройкиБлоковНавигации.ЗначениеНастройки, НЕОПРЕДЕЛЕНО) КАК НастройкиБлокаНавигации
        |ИЗ
        |    Справочник.БлокиНавигации КАК БлокиНавигации
        |        ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.НастройкиБлоковНавигации КАК НастройкиБлоковНавигации
        |        ПО БлокиНавигации.Ссылка = НастройкиБлоковНавигации.БлокНавигации
        |        И НастройкиБлоковНавигации.Пользователь = &ТекущийПользователь
        |ГДЕ
        |    БлокиНавигации.Ссылка В (&БлокиНавигации)
        |    И БлокиНавигации.ПометкаУдаления = ЛОЖЬ");
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::QueryParseError, expect![[r#""#]]);
    }

    #[test]
    fn a_search_for_the_drop_keyword_is_not_a_broken_query() {
        let code = r#"
Процедура Тест(ТекстЗапроса)
    Позиция = СтрНайти(ТекстЗапроса, "УНИЧТОЖИТЬ");
    Позиция2 = СтрНайти(ТекстЗапроса, "УНИЧТОЖИТЬ // ВТ; конец");
    Запрос.Текст = "УНИЧТОЖИТЬ ВТ_Заезды ВТ_Выезды";
    Запрос2.Текст = "УНИЧТОЖИТЬ (ВТ)";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
            QueryParseError @ 5:42..5:51
              message: Не разобран остаток текста запроса
              severity: Warning
            QueryParseError @ 6:33..6:34
              message: Ожидалось имя таблицы после 'УНИЧТОЖИТЬ' / 'DROP'
              severity: Warning
            QueryParseError @ 6:34..6:37
              message: Не разобран остаток текста запроса
              severity: Warning"#]],
        );
    }

    #[test]
    fn a_field_name_holding_a_keyword_does_not_hide_the_error() {
        let code = r#"
Процедура Тест()
    Запрос.Текст = "ВЫБРАТЬ Организация, ИЗ Справочник.Договоры";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:42..3:42
                  message: Пропущен элемент списка
                  severity: Warning"#]],
        );
    }

    #[test]
    fn adjacent_string_literal_sdbl_parses_full_query_and_maps_error_in_tail() {
        let valid = r#"
Процедура Тест()
    Текст1 = "УНИЧТОЖИТЬ" " ВТ";
    Текст2 = "ВЫБРАТЬ " "1 КАК Поле ИЗ Справочник.Договоры";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(valid, DiagnosticCode::QueryParseError, expect![[r#""#]]);

        let invalid = r#"
Процедура Тест()
    Текст = "ВЫБРАТЬ " "1 КАК Поле ИЗ";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            invalid,
            DiagnosticCode::QueryParseError,
            expect![[r#"
                QueryParseError @ 3:38..3:38
                  message: Ожидалось 'идентификатор', встречено конец файла
                  severity: Warning"#]],
        );
    }
}
