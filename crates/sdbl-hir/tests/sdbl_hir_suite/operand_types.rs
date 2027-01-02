//! Operand types the platform rejects: a string without a length limit in a comparison or an
//! aggregate, a value that is never a string around `ПОДОБНО`. The expectations were checked on
//! the platform, the silent ones included. A characteristic value was not: it stays silent
//! because its type is not known from the query.

use std::sync::Arc;

use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};
use sdbl_hir::{lower_sdbl_to_hir, SdblDiagnostic};

fn configuration() -> Arc<Configuration> {
    let number = AttributeType::Number { precision: 10, scale: 2 };
    let mut goods = MetadataObject::new(MdoType::Catalog, "Товары");
    for (name, attr_type) in [
        ("Имя", AttributeType::String { length: Some(80) }),
        ("Текст", AttributeType::String { length: Some(0) }),
        ("Чис", number.clone()),
        ("Бул", AttributeType::Boolean),
        ("Дат", AttributeType::DateTime),
        ("Уид", AttributeType::Uuid),
        ("Хран", AttributeType::ValueStorage),
        ("Родит", AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Товары".into() }),
        ("Вид", AttributeType::CharacteristicValue { name: "Виды".into() }),
        (
            "СтрЧис",
            AttributeType::Composite {
                types: vec![number.clone(), AttributeType::String { length: Some(10) }],
            },
        ),
        ("ЧисДат", AttributeType::Composite { types: vec![number, AttributeType::DateTime] }),
    ] {
        goods.add_attribute(Attribute { name: name.into(), name_en: None, attr_type });
    }
    let mut config = Configuration::new("Тест");
    config.add_metadata_object(goods);
    Arc::new(config)
}

/// Messages of the type findings, in the order of the text.
fn findings(query: &str) -> Vec<String> {
    let parse = parser::parse_sdbl(query);
    assert!(parse.errors().is_empty(), "{query}: {:?}", parse.errors());
    lower_sdbl_to_hir(&parse, Some(configuration()))
        .all_diagnostics()
        .filter(|diagnostic| {
            matches!(
                diagnostic,
                SdblDiagnostic::UnlimitedStringUsage { .. }
                    | SdblDiagnostic::LikeOperandNotString { .. }
            )
        })
        .map(SdblDiagnostic::message)
        .collect()
}

fn findings_where(condition: &str) -> Vec<String> {
    findings(&format!("ВЫБРАТЬ Т.Имя КАК Имя ИЗ Справочник.Товары КАК Т ГДЕ {condition}"))
}

#[track_caller]
fn assert_one(found: &[String], part: &str, query: &str) {
    assert!(matches!(found, [only] if only.contains(part)), "{query}: {found:?}");
}

#[test]
fn a_cast_without_a_length_is_rejected_in_a_comparison() {
    for condition in [
        "(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА)) = Т.Имя",
        "CAST(Т.Имя AS STRING) = Т.Имя",
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА(0)) = Т.Имя",
    ] {
        assert_one(
            &findings_where(condition),
            "в операции сравнения (слева строка неограниченной длины, справа Строка(80))",
            condition,
        );
    }
    for condition in [
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) <> &П",
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) В (\"а\")",
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) МЕЖДУ \"а\" И \"б\"",
        "ЕСТЬNULL(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА), \"\") = \"а\"",
    ] {
        assert_one(&findings_where(condition), "неограниченной длины", condition);
    }
}

#[test]
fn a_limited_string_and_operands_of_different_types_are_compared_freely() {
    for condition in [
        "ВЫРАЗИТЬ(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) КАК СТРОКА(80)) = Т.Имя",
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) ЕСТЬ NULL",
        "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) ПОДОБНО \"а\"",
        "Т.Имя = 1",
        "Т.Чис = \"а\"",
        "Т.Родит = Т.Дат",
        "Т.СтрЧис = Т.Бул",
        "Т.Чис = &П",
    ] {
        assert_eq!(findings_where(condition), Vec::<String>::new(), "{condition}");
    }
}

#[test]
fn a_length_that_is_not_read_does_not_make_the_cast_unlimited() {
    let parse = parser::parse_sdbl(
        "ВЫБРАТЬ 1 ИЗ Справочник.Товары КАК Т ГДЕ ВЫРАЗИТЬ(Т.Имя КАК СТРОКА(99999999999)) = \"а\"",
    );
    let package = lower_sdbl_to_hir(&parse, Some(configuration()));
    assert!(!package
        .all_diagnostics()
        .any(|diagnostic| matches!(diagnostic, SdblDiagnostic::UnlimitedStringUsage { .. })));
}

#[test]
fn a_subquery_list_rejects_a_declared_unlimited_field_but_not_a_cast() {
    let list = "В (ВЫБРАТЬ С.Имя ИЗ Справочник.Товары КАК С)";
    for value in ["Т.Текст", "ВЫРАЗИТЬ(Т.Текст КАК СТРОКА)", "ЕСТЬNULL(Т.Текст, \"\")"]
    {
        assert_one(&findings_where(&format!("{value} {list}")), "в операторе В", value);
    }
    for value in ["ВЫРАЗИТЬ(Т.Имя КАК СТРОКА)", "ЕСТЬNULL(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА), \"\")"]
    {
        let condition = format!("{value} {list}");
        assert_eq!(findings_where(&condition), Vec::<String>::new(), "{condition}");
    }

    let derived = |value: &str| {
        format!(
            "ВЫБРАТЬ Х.А КАК А ИЗ (ВЫБРАТЬ {value} КАК А ИЗ Справочник.Товары КАК Т) КАК Х \
             ГДЕ Х.А {list}"
        )
    };
    assert_eq!(findings(&derived("ВЫРАЗИТЬ(Т.Имя КАК СТРОКА)")), Vec::<String>::new());
    assert_one(&findings(&derived("Т.Текст")), "в операторе В", "производная таблица");

    let temporary = |value: &str| {
        format!(
            "ВЫБРАТЬ {value} КАК А ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т; \
             ВЫБРАТЬ Х.А КАК А ИЗ ВТ КАК Х ГДЕ Х.А {list}"
        )
    };
    assert_eq!(findings(&temporary("ВЫРАЗИТЬ(Т.Имя КАК СТРОКА)")), Vec::<String>::new());
    assert_one(&findings(&temporary("Т.Текст")), "в операторе В", "временная таблица");
}

#[test]
fn an_aggregate_rejects_an_unlimited_string_once() {
    for (call, name) in [
        ("МАКСИМУМ(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА))", "МАКСИМУМ"),
        ("MAX(CAST(Т.Имя AS STRING))", "МАКСИМУМ"),
        ("МИНИМУМ(Т.Текст)", "МИНИМУМ"),
        ("КОЛИЧЕСТВО(Т.Текст)", "КОЛИЧЕСТВО"),
        ("КОЛИЧЕСТВО(РАЗЛИЧНЫЕ Т.Текст)", "КОЛИЧЕСТВО"),
        ("СУММА(Т.Текст)", "СУММА"),
        ("СРЕДНЕЕ(Т.Текст)", "СРЕДНЕЕ"),
    ] {
        let query = format!("ВЫБРАТЬ {call} КАК А ИЗ Справочник.Товары КАК Т");
        assert_one(&findings(&query), &format!("в агрегатной функции {name}"), &query);
    }
    let having = "ВЫБРАТЬ Т.Имя КАК Имя ИЗ Справочник.Товары КАК Т СГРУППИРОВАТЬ ПО Т.Имя \
                  ИМЕЮЩИЕ МАКСИМУМ(Т.Текст) <> \"\"";
    assert_one(&findings(having), "в агрегатной функции МАКСИМУМ", having);
}

#[test]
fn an_aggregate_of_a_limited_value_or_of_totals_is_accepted() {
    for query in [
        "ВЫБРАТЬ МАКСИМУМ(1) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ МАКСИМУМ(Т.Имя) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ МАКСИМУМ(Т.СтрЧис) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ МАКСИМУМ(&П) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ МАКСИМУМ(ПОДСТРОКА(Т.Текст, 1, 5)) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ КОЛИЧЕСТВО(*) КАК А ИЗ Справочник.Товары КАК Т",
        "ВЫБРАТЬ Т.Текст КАК А, Т.Имя КАК Н ИЗ Справочник.Товары КАК Т ИТОГИ МАКСИМУМ(А) ПО Н",
    ] {
        assert_eq!(findings(query), Vec::<String>::new(), "{query}");
    }
}

#[test]
fn a_value_that_is_never_a_string_is_rejected_left_of_like() {
    for value in [
        "1",
        "-1",
        "(1)",
        "1 + 1",
        "ИСТИНА",
        "Т.Чис",
        "-Т.Чис",
        "Т.Чис + Т.Чис",
        "Т.Чис * 2",
        "Т.Бул",
        "Т.Дат",
        "Т.Уид",
        "Т.Хран",
        "Т.Родит",
        "Т.ЧисДат",
        "ВЫРАЗИТЬ(Т.СтрЧис КАК ЧИСЛО)",
        "ЕСТЬNULL(Т.Чис, 0)",
        "ГОД(Т.Дат)",
        "ЗНАЧЕНИЕ(Справочник.Товары.ПустаяСсылка)",
    ] {
        let condition = format!("{value} ПОДОБНО \"А%\"");
        assert_one(&findings_where(&condition), "Значение слева от ПОДОБНО", &condition);
    }
    for aggregate in ["МАКСИМУМ(Т.Чис)", "КОЛИЧЕСТВО(Т.Чис)"] {
        let query = format!(
            "ВЫБРАТЬ 1 КАК А ИЗ Справочник.Товары КАК Т ИМЕЮЩИЕ {aggregate} ПОДОБНО \"А%\""
        );
        assert_one(&findings(&query), "Значение слева от ПОДОБНО", &query);
    }
    assert_one(&findings_where("1 LIKE \"А%\""), "Значение слева от ПОДОБНО", "LIKE");
    assert_one(
        &findings("ВЫБРАТЬ Чис КАК А ИЗ Справочник.Товары ГДЕ Чис ПОДОБНО \"1\""),
        "слева Число(10, 2), шаблон Строка",
        "поле без псевдонима",
    );
    assert_one(
        &findings_where("Т.ЧисДат ПОДОБНО \"А%\""),
        "слева составной тип (Число(10, 2), ДатаВремя)",
        "составной тип",
    );
    let copied = "ВЫБРАТЬ Т.Чис КАК А ПОМЕСТИТЬ ВТ ИЗ Справочник.Товары КАК Т; \
                  ВЫБРАТЬ Х.А КАК А ИЗ ВТ КАК Х ГДЕ Х.А ПОДОБНО \"1\"";
    assert_one(&findings(copied), "Значение слева от ПОДОБНО", copied);
}

#[test]
fn a_pattern_that_is_never_a_string_is_rejected() {
    for pattern in ["1", "Т.Чис", "Т.Дат", "ИСТИНА", "Т.Чис + 1"] {
        let condition = format!("Т.Имя ПОДОБНО {pattern}");
        assert_one(&findings_where(&condition), "Шаблон ПОДОБНО", &condition);
    }
}

#[test]
fn a_value_that_may_be_a_string_stays_silent_around_like() {
    for condition in [
        "&П ПОДОБНО \"А%\"",
        "Т.Имя ПОДОБНО &П",
        "Т.Имя ПОДОБНО \"%\" + &П + \"%\"",
        "Т.Имя + \"а\" ПОДОБНО \"А%\"",
        "\"%\" + &П + \"%\" ПОДОБНО \"А%\"",
        "Т.Имя ПОДОБНО \"А%\"",
        "Т.Текст ПОДОБНО \"А%\"",
        "Т.СтрЧис ПОДОБНО \"А%\"",
        "Т.Вид ПОДОБНО \"А%\"",
        "Т.Родит.Имя ПОДОБНО \"А%\"",
        "ЕСТЬNULL(Т.Чис, \"\") ПОДОБНО \"А%\"",
        "ЕСТЬNULL(Т.Чис, &П) ПОДОБНО \"А%\"",
        "ЕСТЬNULL(Т.Имя, 0) ПОДОБНО \"А%\"",
        "ВЫБОР КОГДА ИСТИНА ТОГДА 1 ИНАЧЕ \"а\" КОНЕЦ ПОДОБНО \"А%\"",
    ] {
        assert_eq!(findings_where(condition), Vec::<String>::new(), "{condition}");
    }
    for query in [
        "ВЫБРАТЬ Х.А КАК А ИЗ (ВЫБРАТЬ 1 КАК А ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ \"а\") КАК Х \
         ГДЕ Х.А ПОДОБНО \"1\"",
        "ВЫБРАТЬ 1 КАК А ПОМЕСТИТЬ ВТ ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ \"а\"; \
         ВЫБРАТЬ Х.А КАК А ИЗ ВТ КАК Х ГДЕ Х.А ПОДОБНО \"1\"",
        "ВЫБРАТЬ NULL КАК А ПОМЕСТИТЬ ВТ; ВЫБРАТЬ Х.А КАК А ИЗ ВТ КАК Х ГДЕ Х.А ПОДОБНО \"1\"",
    ] {
        assert_eq!(findings(query), Vec::<String>::new(), "{query}");
    }
}
